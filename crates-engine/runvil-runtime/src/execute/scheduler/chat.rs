//! The `chat` and `infer` arms: model round dispatch, completion reporting,
//! turn counter advancement, and answer classification.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use runvil_engine_types::emitter::Emitter;
use runvil_engine_types::error::{ErrorCode, ErrorFact};
use runvil_engine_types::event::{Event, ReplyOrigin};
use runvil_engine_types::event_lifecycle;
use runvil_engine_types::ids::RoundId;
use runvil_engine_types::metrics::{CallMetrics, ToolCallEvent};
use runvil_engine_types::tools::ToolInfo;
use runvil_lua::{
    Answer, ChatOutcome, ChatResult, MessageList, OverflowReason, RenderedTools, ToolCallRecord,
    binding_output_reserve, near_limit, precheck, project_messages, reply_message, wire_name_of,
};
use runvil_types::{
    Completion, CompletionResult, Message, ModelBinding, RawExchange, make_completion_error, phrase,
};
use serde_json::{Value, json};

use super::chain::Chain;
use super::{ChainIndex, Continuation, Scheduler};
use crate::execute::context::ReportingHandles;
use crate::execute::run::{Effect, PackToolSets};
use crate::execute::scope::{
    SectionOffers, freeze_tool_sets, offered_packs, validate_binding_schema,
};
use crate::{Error, Result, error};

/// Builds a JSON summary of an outbound model request when `emitter` has
/// debug capture enabled, returning `None` otherwise so normal runs pay no
/// serialization cost.
pub(super) fn debug_request_body(
    emitter: &Emitter,
    binding: &ModelBinding,
    messages: &[Message],
    tools: &[Arc<ToolInfo>],
) -> Option<Box<Value>> {
    if !emitter.captures_debug() {
        return None;
    }
    let body = if tools.is_empty() {
        json!({
            "model": binding.id().name(),
            "messages": messages,
        })
    } else {
        let wrapped: Vec<Value> = tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "function": {
                        "name": tool.effective_wire_name(),
                        "description": &tool.description,
                        "parameters": &tool.input_schema,
                    },
                })
            })
            .collect();
        json!({
            "model": binding.id().name(),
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

/// Reports one served completion's round-level events and returns its
/// outcome beside `(finish_reason, model, metrics)`.
pub(super) fn report_model_turn(
    emitter: &Emitter,
    section: &str,
    turn: u32,
    round: RoundId,
    completion: Completion,
    origin: ReplyOrigin,
) -> (
    CompletionResult,
    Option<String>,
    String,
    Option<CallMetrics>,
) {
    let Completion {
        result: outcome,
        model,
        finish_reason,
        reasoning_content,
        metrics,
        metadata_diagnostics,
        raw,
    } = completion;
    if emitter.captures_debug() {
        let (request, response) = raw.map_or((Value::Null, Value::Null), |raw| {
            let RawExchange { request, response } = raw;
            (request, response)
        });
        emitter.request(section, turn, request);
        emitter.response(
            section,
            turn,
            response,
            finish_reason.clone(),
            reasoning_content.clone(),
        );
    }
    emitter.report(section, event_lifecycle::MODEL_TURN_COMPLETED);
    for message in metadata_diagnostics {
        emitter.emit(section, |section, provenance| {
            Event::ModelMetadataDegraded {
                section,
                provenance,
                turn,
                message,
            }
        });
    }
    if let Some(thinking) = reasoning_content.as_deref().filter(|text| !text.is_empty()) {
        emitter.thinking(section, turn, round, &model, thinking);
    }
    if let CompletionResult::Text(text) = &outcome {
        if finish_reason.as_deref() == Some("length") {
            emitter.report(section, event_lifecycle::MODEL_TURN_TRUNCATED);
        }
        emitter.assistant_reply(
            section,
            turn,
            round,
            text,
            finish_reason.as_deref(),
            &model,
            metrics.as_ref(),
            origin,
        );
    }
    (outcome, finish_reason, model, metrics)
}

/// Applies one infer round's answer.
pub(super) fn accept_infer(
    result: std::result::Result<Box<Completion>, Error>,
    round: RoundId,
    debug_request: Option<Box<Value>>,
    reporting: &ReportingHandles,
    section: &str,
) -> Result<String> {
    let completion = match result {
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
    let (outcome, _, _, _) = report_model_turn(
        &reporting.emitter,
        section,
        turn,
        round,
        completion,
        ReplyOrigin::Infer,
    );
    let malformed = |specific: &str| {
        let code = ErrorCode::MalformedResponse;
        make_completion_error(code, format!("{}: {specific}", phrase(code)))
    };
    match outcome {
        CompletionResult::Text(text) => Ok(text),
        CompletionResult::ToolCalls(_) => Err(malformed(
            "the round sent tool calls, but no tools were advertised",
        )),
    }
}

/// The answer for a round refused as too large by `reason`'s gate.
fn overflow_result(reason: OverflowReason, turn: u32) -> ChatResult {
    ChatResult {
        outcome: ChatOutcome::Overflow(reason),
        finish_reason: None,
        turn,
    }
}

impl Chain {
    /// Applies a section entry's render: merges the rendered tools into
    /// the entry's frozen sets and attaches them to the VM's one list.
    pub(super) fn merge_render(
        &self,
        rendered: Vec<PackToolSets<ToolInfo>>,
    ) -> Result<(MessageList, Arc<RenderedTools>)> {
        let frame = self.frame()?;
        let vm = frame.vm();
        let tool_set = self.ctx.tool_set();
        let frozen = freeze_tool_sets(
            &SectionOffers::read(tool_set, vm)?,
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
    /// Dispatches an `infer` request.
    pub(super) fn dispatch_infer(
        &mut self,
        id: ChainIndex,
        prompt: &str,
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
            let messages = vec![Message::user(prompt)];
            let debug_request = debug_request_body(chain.ctx.emitter(), &binding, &messages, &[]);
            let round = self.effects.number_round(ReplyOrigin::Infer);
            let effect = Effect::Chat {
                binding,
                messages,
                after: None,
                tools: Vec::new(),
                round,
            };
            self.issue(
                id,
                effect,
                Continuation::Infer {
                    round: round.id,
                    debug_request,
                },
            );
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
        let messages = list.to_records();
        if messages.is_empty() {
            return Err(error::make_lua_runtime_error("messages must not be empty"));
        }
        let chain = &self.chains[id];
        let section = chain.section_name();
        let frame = chain.frame()?;
        let vm = frame.vm();
        let binding = if let Some(binding) = binding {
            binding
        } else {
            vm.current_model()?
                .ok_or_else(|| error::make_model_required_error(section))?
        };
        let handles = frame.reporting_handles();
        let emitter = handles.emitter.as_ref();
        let rendered = if let Some(rendered) = frozen.or_else(|| list.rendered_tools()) {
            rendered
        } else {
            let tool_set = chain.ctx.tool_set();
            let offers = SectionOffers::read(tool_set, vm)?;
            let offered = offered_packs(&offers);
            if !offered.is_empty() {
                let effect = Effect::Render {
                    entry: frame.entry_id().to_owned(),
                    binding: binding.clone(),
                    offered,
                };
                self.issue(id, effect, Continuation::Render(Box::new(binding)));
                return Ok(None);
            }
            let frozen = freeze_tool_sets(&offers, offered, tool_set.catalog(), emitter, section)?;
            list.attach_rendered_tools(frozen)
        };
        for binding in &rendered.static_set {
            validate_binding_schema(binding)?;
        }
        let tools: Vec<Arc<ToolInfo>> = rendered
            .static_set
            .iter()
            .map(|binding| Arc::clone(binding.info()))
            .collect();
        let conversation = match project_messages(&messages) {
            Ok(conversation) => conversation,
            Err(failure) => {
                emitter.report(section, event_lifecycle::MODEL_TURN_FAILED);
                return Err(failure);
            }
        };
        if let Some(context) = binding.context() {
            let reserve = binding_output_reserve(
                context,
                binding.invocation().max_tokens,
                binding.max_output(),
            );
            let anchor = chain.anchor.measured(binding.id());
            if let Err(reason) = precheck(&conversation, context, reserve, anchor) {
                emitter.report(section, event_lifecycle::MODEL_TURN_FAILED);
                return Ok(Some(Answer::Chat(Box::new(overflow_result(
                    reason,
                    handles.turns.load(Ordering::Relaxed),
                )))));
            }
            if near_limit(list, &conversation, context, reserve, anchor) {
                return Ok(Some(Answer::Chat(Box::new(overflow_result(
                    OverflowReason::Precheck,
                    handles.turns.load(Ordering::Relaxed),
                )))));
            }
        }
        let debug_request = debug_request_body(emitter, &binding, &conversation, &tools);
        self.chains[id]
            .anchor
            .sending(binding.id().clone(), conversation.clone());
        let round = self.effects.number_round(ReplyOrigin::Chat);
        let after = list.commit(round.id, binding.render_info(), &conversation);
        let effect = Effect::Chat {
            binding,
            messages: conversation,
            after,
            tools,
            round,
        };
        self.issue(
            id,
            effect,
            Continuation::Chat {
                round: round.id,
                debug_request,
            },
        );
        Ok(None)
    }

    /// Classifies one arrived chat round into the chain's answer, emitting
    /// the round's events through the chain's task-scoped emitter.
    pub(super) fn accept_chat(
        &mut self,
        id: ChainIndex,
        round: RoundId,
        debug_request: Option<Box<Value>>,
        result: Result<Box<Completion>>,
    ) -> Result<Result<Answer>> {
        let completion = match result {
            Ok(completion) => *completion,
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
                            Ok(Box::new(overflow_result(OverflowReason::Provider, turn)))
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
                self.chains[id].anchor.settle(None, None);
                return Ok(failure.map(Answer::Chat));
            }
        };
        let (result, usage) = {
            let chain = &self.chains[id];
            let section = chain.section_name();
            let frame = chain.frame()?;
            let reporting = frame.reporting_handles();
            let turn = advance_turn(&reporting.turns);
            let (outcome, finish_reason, model, metrics) = report_model_turn(
                &reporting.emitter,
                section,
                turn,
                round,
                completion,
                ReplyOrigin::Chat,
            );
            let result = match outcome {
                CompletionResult::Text(text) => Ok(ChatResult {
                    outcome: ChatOutcome::Reply(text),
                    finish_reason,
                    turn,
                }),
                CompletionResult::ToolCalls(calls) => {
                    let vm = frame.vm();
                    let frozen = vm.messages().rendered_tools().ok_or_else(|| {
                        error::make_internal_error(
                            "a parked chat round's section holds its frozen sets",
                        )
                    })?;
                    let tool_set = chain.ctx.tool_set();
                    let events: Vec<ToolCallEvent> = calls
                        .iter()
                        .map(|call| {
                            let tool = frozen.binding(call.name()).map(|(binding, _)| binding.id());
                            let vendor = tool.and_then(|id| tool_set.vendor_for(id));
                            ToolCallEvent::new(
                                call.id(),
                                call.name(),
                                Value::Object(call.arguments.clone()),
                            )
                            .with_tool(tool.cloned())
                            .with_vendor(vendor.map(str::to_owned))
                        })
                        .collect();
                    reporting
                        .emitter
                        .assistant_tool_calls(section, turn, round, &model, &events);
                    if let Some(rogue) = calls
                        .iter()
                        .find(|call| frozen.binding(call.name()).is_none())
                    {
                        reporting
                            .emitter
                            .report(section, event_lifecycle::TOOL_CALL_FAILED);
                        let static_aliases: Vec<&str> = frozen
                            .static_set
                            .iter()
                            .map(runvil_lua::ToolBinding::alias)
                            .collect();
                        let global_exists = tool_set
                            .catalog()
                            .tools()
                            .iter()
                            .any(|(_, info)| wire_name_of(info) == rogue.name());
                        Err(error::make_out_of_scope_tool_error(
                            rogue.name(),
                            global_exists,
                            &static_aliases,
                            !frozen.dynamic_set.is_empty(),
                        ))
                    } else {
                        let records = calls
                            .into_iter()
                            .map(|call| {
                                ToolCallRecord::new(
                                    call.id,
                                    call.name,
                                    Value::Object(call.arguments),
                                )
                                .with_thought_signature(call.thought_signature)
                            })
                            .collect();
                        Ok(ChatResult {
                            outcome: ChatOutcome::ToolCalls(records),
                            finish_reason,
                            turn,
                        })
                    }
                }
            };
            let usage = metrics.and_then(|metrics| metrics.usage);
            (result, usage)
        };
        let reply = result
            .as_ref()
            .ok()
            .and_then(|chat_result| reply_message(&chat_result.outcome));
        self.chains[id].anchor.settle(reply, usage.as_ref());
        Ok(result.map(|result| Answer::Chat(Box::new(result))))
    }
}

#[cfg(test)]
#[path = "chat-tests.rs"]
mod tests;
