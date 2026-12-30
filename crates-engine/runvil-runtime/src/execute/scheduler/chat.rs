//! The `chat` and `infer` arms: model round dispatch, completion reporting,
//! turn counter advancement, and answer classification.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use runvil_context::{
    ContextAdmission, InferenceResponse, OverflowReason, Projection, SharedItem, TokenBudget,
    chat_has_tools,
};
use runvil_engine_types::emitter::Emitter;
use runvil_engine_types::event::Event;
use runvil_engine_types::event_lifecycle;
use runvil_engine_types::metrics::ToolCallEvent;
use runvil_lua::{Answer, ChatOutcome, ChatResult, MessageList, RenderedTools};
use runvil_types::{
    Error, ErrorCode, ErrorFact, InferenceRoundId, InferenceRoundOrigin, InferenceStopReason,
    ModelBinding, ModelDescriptor, RawProviderExchange, ToolDescriptor, ToolOffer,
};
use serde_json::{Value, json};

use super::chain::Chain;
use super::models::{rebuild_binding, resolve_query, role_of, target_of};
use super::{ChainIndex, Continuation, Scheduler};
use crate::execute::context::ReportingHandles;
use crate::execute::run::{Effect, PackToolSets};
use crate::execute::scope::{SectionOffers, freeze_tool_sets, frozen_tools, offered_packs};
use crate::{Result, error};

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

/// The answer for a round refused as too large by `reason`'s gate.
fn overflow_result(reason: OverflowReason, turn: u32, binding: Option<ModelBinding>) -> ChatResult {
    ChatResult {
        outcome: ChatOutcome::Overflow(reason),
        finish_reason: None,
        turn,
        binding,
    }
}

impl Chain {
    fn validate_model(&self, binding: &ModelBinding, has_tools: bool) -> Result<()> {
        if !self.ctx.resumed() && binding.deployment().is_none() {
            return Err(error::make_model_required_error(self.section_name()));
        }
        // The caller checks deferred roles when resolving live requests.
        if binding.deployment().is_some() {
            binding.effective_options(has_tools)?;
        }
        Ok(())
    }

    fn admit_chat(
        &self,
        binding: &ModelBinding,
        conversation: &Projection,
        tools: &[Arc<ToolDescriptor>],
    ) -> Result<ContextAdmission> {
        self.validate_model(binding, chat_has_tools(conversation, tools))?;
        let info = binding.render_info();
        let budget = TokenBudget::new(&info, binding.invocation().max_tokens);
        let anchor = self.anchor.measured(binding.id());
        Ok(conversation.admission(binding.id(), budget, anchor))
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
                chain
                    .frame()?
                    .vm()
                    .current_model()?
                    .ok_or_else(|| error::make_model_required_error(chain.section_name()))?
            };
            chain.validate_model(&binding, false)?;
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
        resolved: bool,
    ) -> Result<()> {
        match self.prepare_chat(id, list, binding, frozen, resolved) {
            Ok(None) => Ok(()),
            Ok(Some(answer)) => self.answer_inline(id, Ok(answer)),
            Err(error) => self.answer_inline(id, Err(error)),
        }
    }

    /// Completes pre-chat model resolution and continues into `dispatch_round`.
    pub(super) fn finish_chat_resolve(
        &mut self,
        id: ChainIndex,
        list: &MessageList,
        base: &ModelBinding,
        info: Option<Box<ModelDescriptor>>,
    ) -> Result<()> {
        let chain = &self.chains[id];
        if info.is_none() && !chain.ctx.resumed() && role_of(base.alias()).is_some() {
            return self.answer_inline(
                id,
                Err(error::make_model_required_error(chain.section_name())),
            );
        }
        let binding = rebuild_binding(base, info.map(|boxed| *boxed));
        self.chains[id].round_binding = Some(binding.clone());
        self.dispatch_round(id, list, Some(binding), None, true)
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
        resolved: bool,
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
                .ok_or_else(|| error::make_model_required_error(self.chains[id].section_name()))?
        };
        let cached = if resolved {
            None
        } else {
            self.chains[id].round_binding.clone().filter(|cached| {
                cached.alias() == requested.alias() && cached.invocation() == requested.invocation()
            })
        };
        let already_resolved = resolved || cached.is_some();
        let chain = &self.chains[id];
        let section = chain.section_name();
        let frame = chain.frame()?;
        let vm = frame.vm();
        let binding = cached.unwrap_or(requested);
        if !already_resolved {
            let query = resolve_query(
                target_of(&binding),
                Some(binding.invocation().clone()),
                false,
                binding.required_thinking(),
                binding.minimum_context(),
            );
            self.issue(
                id,
                Effect::Models(query),
                Continuation::ChatResolve {
                    list: list.clone(),
                    binding: Box::new(binding),
                },
            )
            .ok_or_else(error::make_stamp_limit_error)?;
            return Ok(None);
        }
        let handles = frame.reporting_handles();
        let emitter = handles.emitter.as_ref();
        let rendered = if let Some(rendered) = frozen.or_else(|| list.rendered_tools()) {
            rendered
        } else {
            let tool_set = chain.ctx.tool_set();
            let offers = SectionOffers::read(vm)?;
            let offered = offered_packs(&offers);
            if !offered.is_empty() {
                // A Pack may change the offered tools at render time. Check
                // the binding now and the actual Static Set after rendering.
                chain.validate_model(&binding, false)?;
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
        let admission = chain.admit_chat(&binding, &conversation, &tools)?;
        if admission != ContextAdmission::Fit {
            if admission == ContextAdmission::Hard {
                emitter.report(section, event_lifecycle::MODEL_TURN_FAILED);
            }
            return Ok(Some(Answer::Chat(Box::new(overflow_result(
                OverflowReason::Precheck,
                handles.turns.load(Ordering::Relaxed),
                Some(binding),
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
            binding: binding.clone(),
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
                binding: Box::new(binding),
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
        binding: ModelBinding,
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
                                Some(binding),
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
                                binding: Some(binding),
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
                self.chains[id].anchor.settle(None, None);
                if !matches!(
                    failure,
                    Ok(ref chat) if matches!(chat.outcome, ChatOutcome::Overflow(_))
                ) {
                    self.chains[id].round_binding = None;
                }
                return Ok(failure.map(Answer::Chat));
            }
        };
        let resolved = rebuild_binding(&binding, Some((*dispatch_model).clone()));
        let turn = {
            let chain = &self.chains[id];
            let section = chain.section_name();
            let frame = chain.frame()?;
            frame
                .vm()
                .messages()
                .set_round_model(round, *dispatch_model);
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
                    let error = error::make_out_of_scope_tool_error(
                        rogue.name(),
                        global_exists,
                        &static_aliases,
                        !frozen.dynamic_set().is_empty(),
                    );
                    self.chains[id].anchor.settle(None, None);
                    self.chains[id].round_binding = None;
                    return Ok(Err(error));
                }
            }
            turn
        };
        self.chains[id]
            .anchor
            .settle(Some(completion.output()), completion.usage());
        self.chains[id].round_binding = None;
        Ok(Ok(Answer::Chat(Box::new(ChatResult {
            finish_reason: Some(completion.stop_reason().as_str().to_owned()),
            outcome: ChatOutcome::Reply(completion),
            turn,
            binding: Some(resolved),
        }))))
    }
}

#[cfg(test)]
#[path = "chat-tests.rs"]
mod tests;
