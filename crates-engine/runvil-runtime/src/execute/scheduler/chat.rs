//! The `chat` and `infer` arms: model round dispatch, completion reporting,
//! turn counter advancement, and answer classification.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use runvil_context::{
    ContextAdmission, InferenceRequest, InferenceResponse, OverflowReason, Projection, SharedItem,
    TokenBudget, validate_chat_request,
};
use runvil_engine_types::emitter::Emitter;
use runvil_engine_types::event::Event;
use runvil_engine_types::event_lifecycle;
use runvil_engine_types::metrics::ToolCallEvent;
use runvil_lua::{Answer, ChatOutcome, ChatResult, MessageList, RenderedTools};
use runvil_types::{
    Error, ErrorCode, ErrorFact, InferenceRound, InferenceRoundId, InferenceRoundOrigin,
    InferenceStopReason, ModelBinding, ModelDescriptor, RawProviderExchange, ToolDescriptor,
    ToolOffer,
};
use serde_json::{Value, json};

use super::chain::Chain;
use super::{ChainIndex, Continuation, Scheduler};
use crate::execute::context::ReportingHandles;
use crate::execute::run::{Effect, PackToolSets};
use crate::execute::scope::{SectionOffers, freeze_tool_sets, frozen_tools, offered_packs};
use crate::execute::{EffectAnswer, LiveWork};
use crate::{Result, error};

#[cfg(test)]
std::thread_local! {
    pub(in crate::execute) static LIVE_PRECHECKS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// Builds a JSON summary of an outbound model request when `emitter` has
/// debug capture enabled, returning `None` otherwise so normal runs pay no
/// serialization cost.
pub(super) fn debug_request_body(
    emitter: &Emitter,
    binding: &ModelBinding,
    messages: &[SharedItem],
    tools: &[Arc<ToolDescriptor>],
) -> Option<Box<Value>> {
    if !emitter.captures_debug() {
        return None;
    }
    let body = if tools.is_empty() {
        json!({
            "model": binding.deployment().map(runvil_types::ModelId::name),
            "messages": messages,
        })
    } else {
        let wrapped: Vec<_> = tools
            .iter()
            .map(|tool| ToolOffer::from(tool.as_ref()))
            .collect();
        json!({
            "model": binding.deployment().map(runvil_types::ModelId::name),
            "messages": messages,
            "tools": wrapped,
        })
    };
    Some(Box::new(body))
}

/// Emits the debug `Request` and `Response` pair for a model round that
/// returned `Err(error)` (including `EmptyReply`), when debug capture is on.
pub(super) fn report_failed_debug(
    emitter: &Emitter,
    section: &str,
    turn: u32,
    request: Option<Box<Value>>,
    error: &Error,
) {
    if !emitter.captures_debug() {
        return;
    }
    let finish_reason = error
        .facts
        .get(&ErrorFact::FinishReason)
        .and_then(Value::as_str)
        .map(str::to_owned);
    let response = json!({
        "error": {
            "code": error.code.tag(),
            "message": error.message,
        }
    });
    emitter.request(section, turn, request.map_or(Value::Null, |boxed| *boxed));
    emitter.response(section, turn, response, finish_reason, None);
}

/// Advances the shared turn counter, returning the 1-based index of the
/// turn just started. The counter saturates at `u32::MAX`.
pub(in crate::execute) fn advance_turn(turns: &AtomicU32) -> u32 {
    turns
        .update(Ordering::Relaxed, Ordering::Relaxed, |current| {
            current.saturating_add(1)
        })
        .saturating_add(1)
}

/// Reports each channel once, even when the same turn also requests tools.
pub(super) fn report_model_turn(
    emitter: &Emitter,
    section: &str,
    turn: u32,
    round: InferenceRoundId,
    completion: &mut InferenceResponse,
    origin: InferenceRoundOrigin,
) -> String {
    let reasoning_content = completion.reasoning_content();
    if emitter.captures_debug() {
        let (request, response) = completion
            .raw
            .take()
            .map_or((Value::Null, Value::Null), |raw| {
                let RawProviderExchange { request, response } = raw;
                (request, response)
            });
        emitter.request(section, turn, request);
        emitter.emit(section, |section, provenance| Event::Response {
            section,
            provenance,
            turn,
            body: response,
            finish_reason: Some(completion.stop_reason().as_str().to_owned()),
            reasoning_content: reasoning_content.clone(),
        });
    }
    emitter.report(section, event_lifecycle::MODEL_TURN_COMPLETED);
    for message in std::mem::take(&mut completion.metadata_diagnostics) {
        emitter.emit(section, |section, provenance| {
            Event::ModelMetadataDegraded {
                section,
                provenance,
                turn,
                message,
            }
        });
    }
    if let Some(thinking) = reasoning_content.filter(|text| !text.is_empty()) {
        emitter.thinking(section, turn, round, completion.model(), thinking);
    }
    let text = completion.visible_text();
    if !text.is_empty()
        || completion.metrics().is_some()
        || completion.iter_pending_calls().next().is_none()
    {
        if completion.stop_reason() == &InferenceStopReason::Length {
            emitter.report(section, event_lifecycle::MODEL_TURN_TRUNCATED);
        }
        emitter.assistant_reply(
            section,
            turn,
            round,
            &text,
            Some(completion.stop_reason().as_str()),
            completion.model(),
            completion.metrics(),
            origin,
        );
    }
    text
}

/// Applies one infer round's answer.
pub(super) fn accept_infer(
    result: std::result::Result<Box<InferenceResponse>, Error>,
    round: InferenceRoundId,
    debug_request: Option<Box<Value>>,
    reporting: &ReportingHandles,
    section: &str,
) -> Result<String> {
    let mut completion = match result {
        Ok(completion) => *completion,
        Err(error) => {
            let turn = reporting.turns.load(Ordering::Relaxed).saturating_add(1);
            report_failed_debug(&reporting.emitter, section, turn, debug_request, &error);
            reporting
                .emitter
                .report(section, event_lifecycle::MODEL_TURN_FAILED);
            return Err(error);
        }
    };
    let turn = advance_turn(&reporting.turns);
    let text = report_model_turn(
        &reporting.emitter,
        section,
        turn,
        round,
        &mut completion,
        InferenceRoundOrigin::Infer,
    );
    if completion.iter_pending_calls().next().is_none() {
        Ok(text)
    } else {
        Err(Error::malformed(
            "the round sent tool calls, but no tools were advertised",
        ))
    }
}

/// Both gates compact against the allowance computed at admission.
fn overflow_result(reason: OverflowReason, turn: u32, input_limit: Option<u32>) -> ChatResult {
    ChatResult {
        outcome: ChatOutcome::Overflow {
            reason,
            input_limit,
        },
        finish_reason: None,
        turn,
    }
}

impl Chain {
    fn admit_chat(
        &self,
        binding: &ModelBinding,
        conversation: &Projection,
        tools: &[Arc<ToolDescriptor>],
    ) -> Result<(ContextAdmission, Option<u32>)> {
        let info = binding.render_info();
        let options = binding.effective_options(false)?;
        validate_chat_request(&info, conversation, tools, &options)?;
        let budget = TokenBudget::new(&info, options.max_tokens);
        let anchor = self.anchor.measured(binding.id());
        let admission = conversation.admission(binding.id(), budget, anchor);
        Ok((admission, budget.input_limit()))
    }

    /// Applies a section entry's render: merges the rendered tools into
    /// the entry's frozen sets and attaches them to the VM's one list.
    pub(super) fn merge_render(
        &self,
        rendered: Vec<PackToolSets<ToolDescriptor>>,
    ) -> Result<(MessageList, Arc<RenderedTools>)> {
        let frame = self.frame()?;
        let vm = frame.vm();
        let tool_set = self.ctx.tool_set();
        let frozen = freeze_tool_sets(
            &SectionOffers::read(vm)?,
            rendered,
            tool_set.catalog(),
            frame.reporting_handles().emitter.as_ref(),
            self.section_name(),
        )?;
        let list = vm.messages().clone();
        let attached = list.attach_rendered_tools(frozen);
        Ok((list, attached))
    }
}

impl Scheduler {
    /// Issuance fixes the conversation and offers. A replacement must fit
    /// that request as issued, even if it kept the same deployment ID.
    pub(super) fn live_chat(
        &self,
        id: ChainIndex,
        issued: &ModelBinding,
        messages: Projection,
        tools: &[Arc<ToolDescriptor>],
        round: InferenceRound,
    ) -> LiveWork {
        let prepare = || -> Result<LiveWork> {
            let binding = self.models()?.rebind(issued)?;
            let request = InferenceRequest::from_binding(&binding, messages, tools)?;
            if round.origin == InferenceRoundOrigin::Chat
                && !self.chains[id].anchor.already_admitted(&request)
            {
                #[cfg(test)]
                LIVE_PRECHECKS.set(LIVE_PRECHECKS.get() + 1);
                let budget = TokenBudget::new(&binding.render_info(), request.options().max_tokens);
                let anchor = self.chains[id].anchor.measured(request.model());
                request
                    .projection()
                    .precheck(request.model(), budget, anchor)
                    .map_err(|reason| runvil_lua::make_context_exhausted_error(reason.tag()))?;
            }
            Ok(LiveWork::Chat {
                binding,
                request,
                round,
            })
        };
        prepare().unwrap_or_else(|error| LiveWork::Answer(EffectAnswer::Chat(Err(error))))
    }

    /// Check the actual target before any Pack sees this render.
    pub(super) fn live_render(
        &self,
        issued: &ModelBinding,
        entry: String,
        offered: Vec<PackToolSets<ToolDescriptor>>,
    ) -> LiveWork {
        let binding = match self.models().and_then(|models| models.rebind(issued)) {
            Ok(binding) => binding,
            Err(error) => return LiveWork::Answer(EffectAnswer::RenderFailed(error)),
        };
        let model = binding.render_info();
        match binding
            .effective_options(false)
            .and_then(|options| validate_chat_request(&model, &[], &offered, &options))
        {
            Ok(()) => LiveWork::Render {
                entry,
                model,
                offered,
            },
            Err(error) => LiveWork::Answer(EffectAnswer::RenderFailed(error)),
        }
    }

    /// Dispatches an `infer` request directly as [`Effect::Chat`].
    pub(super) fn dispatch_infer(
        &mut self,
        id: ChainIndex,
        prompt: String,
        binding: Option<ModelBinding>,
    ) -> Result<()> {
        let prepared: Result<()> = (|| {
            let chain = &self.chains[id];
            let binding = if let Some(binding) = binding {
                binding
            } else {
                chain.frame()?.vm().current_model()?.ok_or_else(|| {
                    runvil_types::Error::phrased(runvil_types::ErrorCode::ModelRequired)
                })?
            };
            let binding = self.models()?.rebind(&binding)?;
            let info = binding.render_info();
            info.validate_chat()?;
            let messages = runvil_context::Projection::from(vec![SharedItem::user(prompt)]);
            let debug_request = debug_request_body(chain.ctx.emitter(), &binding, &messages, &[]);
            let round = self.effects.number_round(InferenceRoundOrigin::Infer);
            let effect = Effect::Chat {
                binding,
                messages,
                after: None,
                tools: Vec::new(),
                round,
                frozen_tools: None,
            };
            self.issue(
                id,
                effect,
                Continuation::Infer {
                    round: round.id,
                    debug_request,
                },
            )
            .ok_or_else(error::make_stamp_limit_error)?;
            Ok(())
        })();
        match prepared {
            Ok(()) => Ok(()),
            Err(error) => self.answer_inline(id, Err(error)),
        }
    }

    /// Dispatches a `chat` request: one tool-capable model round over the
    /// author's message list.
    pub(super) fn dispatch_chat(
        &mut self,
        id: ChainIndex,
        list: &MessageList,
        binding: Option<ModelBinding>,
        frozen: Option<Arc<RenderedTools>>,
    ) -> Result<()> {
        match self.prepare_chat(id, list, binding, frozen) {
            Ok(None) => Ok(()),
            Ok(Some(answer)) => self.answer_inline(id, Ok(answer)),
            Err(error) => self.answer_inline(id, Err(error)),
        }
    }

    /// The fallible half of chat dispatch. Returns `Ok(None)` when an
    /// effect was issued and `Ok(Some(answer))` when a precheck overflow
    /// answered the round inline.
    fn prepare_chat(
        &mut self,
        id: ChainIndex,
        list: &MessageList,
        binding: Option<ModelBinding>,
        frozen: Option<Arc<RenderedTools>>,
    ) -> Result<Option<Answer>> {
        if list.is_empty() {
            return Err(error::make_lua_runtime_error("messages must not be empty"));
        }
        let requested = if let Some(binding) = binding {
            binding
        } else {
            self.chains[id]
                .frame()?
                .vm()
                .current_model()?
                .ok_or_else(|| {
                    runvil_types::Error::phrased(runvil_types::ErrorCode::ModelRequired)
                })?
        };
        let chain = &self.chains[id];
        let section = chain.section_name();
        let frame = chain.frame()?;
        let vm = frame.vm();
        let binding = self.models()?.rebind(&requested)?;
        let handles = frame.reporting_handles();
        let emitter = handles.emitter.as_ref();
        let rendered = if let Some(rendered) = frozen.or_else(|| list.rendered_tools()) {
            rendered
        } else {
            let tool_set = chain.ctx.tool_set();
            let offers = SectionOffers::read(vm)?;
            let offered = offered_packs(&offers);
            if !offered.is_empty() {
                validate_chat_request(
                    &binding.render_info(),
                    &[],
                    &offered,
                    &binding.effective_options(false)?,
                )?;
                let effect = Effect::Render {
                    entry: frame.entry_id().to_owned(),
                    binding: binding.clone(),
                    offered,
                };
                self.issue(id, effect, Continuation::Render(Box::new(binding)))
                    .ok_or_else(error::make_stamp_limit_error)?;
                return Ok(None);
            }
            let frozen = freeze_tool_sets(&offers, offered, tool_set.catalog(), emitter, section)?;
            list.attach_rendered_tools(frozen)
        };
        let tools: Vec<Arc<ToolDescriptor>> = rendered
            .static_set()
            .iter()
            .map(|bound| Arc::clone(bound.descriptor()))
            .collect();
        let conversation = match list.project() {
            Ok(conversation) => conversation,
            Err(failure) => {
                emitter.report(section, event_lifecycle::MODEL_TURN_FAILED);
                return Err(failure);
            }
        };
        runvil_context::validate_history(&conversation)?;
        let (admission, input_limit) = chain.admit_chat(&binding, &conversation, &tools)?;
        if admission != ContextAdmission::Fit {
            if admission == ContextAdmission::Hard {
                emitter.report(section, event_lifecycle::MODEL_TURN_FAILED);
            }
            return Ok(Some(Answer::Chat(Box::new(overflow_result(
                OverflowReason::Precheck,
                handles.turns.load(Ordering::Relaxed),
                input_limit,
            )))));
        }
        let frozen_tools = frozen_tools(frame.entry_id(), &rendered, chain.ctx.tool_set())?;
        let debug_request = debug_request_body(emitter, &binding, &conversation, &tools);
        if let Some(model) = binding.deployment() {
            self.chains[id]
                .anchor
                .sending(model.clone(), conversation.clone());
        }
        let round = self.effects.number_round(InferenceRoundOrigin::Chat);
        let info = binding.deployment().map(|_| binding.render_info());
        let after = list.commit(round.id, info, &conversation);
        let effect = Effect::Chat {
            binding,
            messages: conversation,
            after,
            tools,
            round,
            frozen_tools: Some(frozen_tools),
        };
        self.issue(
            id,
            effect,
            Continuation::Chat {
                round: round.id,
                debug_request,
                input_limit,
            },
        )
        .ok_or_else(error::make_stamp_limit_error)?;
        Ok(None)
    }

    /// Classifies one arrived chat round into the chain's answer, emitting
    /// the round's events through the chain's task-scoped emitter.
    pub(super) fn accept_chat(
        &mut self,
        id: ChainIndex,
        round: InferenceRoundId,
        debug_request: Option<Box<Value>>,
        input_limit: Option<u32>,
        result: Result<(Box<InferenceResponse>, Box<ModelDescriptor>)>,
    ) -> Result<Result<Answer>> {
        let (mut completion, dispatch_model) = match result {
            Ok(pair) => pair,
            Err(mut error) => {
                let failure = {
                    let chain = &self.chains[id];
                    let section = chain.section_name();
                    let reporting = chain.frame()?.reporting_handles();
                    match error.code {
                        ErrorCode::ContextOverflow => {
                            let turn = reporting.turns.load(Ordering::Relaxed);
                            report_failed_debug(
                                &reporting.emitter,
                                section,
                                turn.saturating_add(1),
                                debug_request,
                                &error,
                            );
                            reporting
                                .emitter
                                .report(section, event_lifecycle::MODEL_TURN_FAILED);
                            Ok(Box::new(overflow_result(
                                OverflowReason::Provider,
                                turn,
                                input_limit,
                            )))
                        }
                        ErrorCode::EmptyReply => {
                            let turn = advance_turn(&reporting.turns);
                            report_failed_debug(
                                &reporting.emitter,
                                section,
                                turn,
                                debug_request,
                                &error,
                            );
                            reporting
                                .emitter
                                .report(section, event_lifecycle::MODEL_TURN_COMPLETED);
                            let finish_reason = match error.facts.remove(&ErrorFact::FinishReason) {
                                Some(Value::String(reason)) => Some(reason),
                                _ => None,
                            };
                            Ok(Box::new(ChatResult {
                                outcome: ChatOutcome::Empty(Some(error.prose)),
                                finish_reason,
                                turn,
                            }))
                        }
                        _ => {
                            let turn = reporting.turns.load(Ordering::Relaxed).saturating_add(1);
                            report_failed_debug(
                                &reporting.emitter,
                                section,
                                turn,
                                debug_request,
                                &error,
                            );
                            reporting
                                .emitter
                                .report(section, event_lifecycle::MODEL_TURN_FAILED);
                            Err(error)
                        }
                    }
                };
                self.chains[id].anchor.discard();
                return Ok(failure.map(Answer::Chat));
            }
        };
        let mut invalid_call = None;
        let turn = {
            let chain = &self.chains[id];
            let section = chain.section_name();
            let frame = chain.frame()?;
            let reporting = frame.reporting_handles();
            let turn = advance_turn(&reporting.turns);
            report_model_turn(
                &reporting.emitter,
                section,
                turn,
                round,
                &mut completion,
                InferenceRoundOrigin::Chat,
            );
            let mut calls = completion.iter_pending_calls().peekable();
            if calls.peek().is_some() {
                let vm = frame.vm();
                let frozen = vm.messages().rendered_tools().ok_or_else(|| {
                    error::make_internal_error(
                        "a parked chat round's section holds its frozen sets",
                    )
                })?;
                let tool_set = chain.ctx.tool_set();
                let mut rogue = None;
                let events = || {
                    calls
                        .by_ref()
                        .map(|call| {
                            let tool = frozen
                                .tools()
                                .binding(call.name())
                                .map(|(bound, _)| bound.id());
                            if tool.is_none() && rogue.is_none() {
                                rogue = Some(call);
                            }
                            let vendor = tool.and_then(|id| tool_set.vendor_for(id));
                            ToolCallEvent::new(
                                call.id(),
                                call.name(),
                                Value::Object(call.arguments.clone()),
                            )
                            .with_tool(tool.cloned())
                            .with_vendor(vendor.map(str::to_owned))
                        })
                        .collect()
                };
                reporting.emitter.assistant_tool_calls(
                    section,
                    turn,
                    round,
                    completion.model(),
                    events,
                );
                // A closed sink skips the builder. Check any calls it did
                // not consume so reporting never decides authorization.
                if let Some(rogue) = rogue
                    .or_else(|| calls.find(|call| frozen.tools().binding(call.name()).is_none()))
                {
                    reporting
                        .emitter
                        .report(section, event_lifecycle::TOOL_CALL_FAILED);
                    let static_aliases: Vec<&str> = frozen
                        .static_set()
                        .iter()
                        .map(runvil_tools::BoundTool::wire_name)
                        .collect();
                    let global_exists = tool_set
                        .catalog()
                        .tools()
                        .iter()
                        .any(|(_, info)| info.effective_wire_name() == rogue.name());
                    invalid_call = Some(error::make_out_of_scope_tool_error(
                        rogue.name(),
                        global_exists,
                        &static_aliases,
                        !frozen.dynamic_set().is_empty(),
                    ));
                }
            }
            turn
        };
        let chain = &mut self.chains[id];
        let answer = if let Some(error) = invalid_call {
            chain.anchor.discard();
            Err(error)
        } else {
            chain.anchor.settle(dispatch_model.id(), &completion);
            Ok(Answer::Chat(Box::new(ChatResult {
                finish_reason: Some(completion.stop_reason().as_str().to_owned()),
                outcome: ChatOutcome::Reply(completion),
                turn,
            })))
        };
        chain
            .frame()?
            .vm()
            .messages()
            .set_round_model(round, *dispatch_model);
        Ok(answer)
    }
}

#[cfg(test)]
#[path = "chat-tests.rs"]
mod tests;
