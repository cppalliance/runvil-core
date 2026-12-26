//! The suites' chat client: a scripted model played in process.
//!
//! The Engine emits each round as a `Chat` effect for the caller to perform.
//! [`ScriptedChat`] answers each round from a fixed script instead, with
//! no HTTP and no wire code, and records what every round carried so a
//! suite asserts on the effect rather than on a request body. The reply
//! constructors beside it - `text`, `text_finish`, `calls`, and `fail` -
//! write the script, and they stay crate-private because only the in-crate
//! suites use them; the bench builds its one reply from the variant
//! directly.
//!
//! A script answers as many rounds as it holds replies. A round past its
//! end panics, and the scenario fails a run that leaves replies unused, so
//! a test fails when its run asks the model one time more or one time
//! fewer than it scripted. The bench answers every round of every
//! iteration with one reply through [`ScriptedChat::repeating`], from the
//! same model through the `test-support` feature.

use std::sync::{Arc, Mutex, PoisonError};

use runvil_types::{
    BlockContent, Error, ErrorCode, ErrorFact, InferenceMetrics, InferenceOptions,
    InferenceResponse, InferenceStopReason, Message, MessageBlock, MessageRole, ModelBinding,
    ModelBindingOptions, ModelId, ToolCall, ToolDescriptor, chat_has_tools, phrase,
};
use serde_json::Value;

/// The server model the reply builders name.
pub(crate) const MOCK_MODEL: &str = "mock-model";

/// A text reply naming [`MOCK_MODEL`], with no finish reason, reasoning,
/// or metrics.
#[must_use]
pub(crate) fn text(content: &str) -> ScriptedReply {
    mock_text(content, None)
}

/// A text reply naming [`MOCK_MODEL`] that the backend stopped with
/// `finish_reason`.
#[must_use]
pub(crate) fn text_finish(content: &str, finish_reason: &str) -> ScriptedReply {
    mock_text(content, Some(finish_reason))
}

/// A text reply naming [`MOCK_MODEL`], with no reasoning or metrics.
fn mock_text(content: &str, finish_reason: Option<&str>) -> ScriptedReply {
    ScriptedReply::Text {
        model: MOCK_MODEL.to_owned(),
        content: content.to_owned(),
        finish_reason: finish_reason.map(str::to_owned),
        reasoning: None,
        metrics: None,
    }
}

/// A tool-call batch naming [`MOCK_MODEL`].
///
/// Each call is its id, wire name, and JSON-encoded arguments, in batch
/// order.
///
/// # Panics
/// When a call's arguments are not JSON.
#[must_use]
#[track_caller]
pub(crate) fn calls(calls: &[(&str, &str, &str)]) -> ScriptedReply {
    let calls = calls
        .iter()
        .map(|&(id, name, arguments)| {
            let arguments = serde_json::from_str(arguments)
                .unwrap_or_else(|error| panic!("call {id} arguments {arguments:?}: {error}"));
            (id.to_owned(), name.to_owned(), arguments)
        })
        .collect();
    ScriptedReply::ToolCalls {
        model: MOCK_MODEL.to_owned(),
        calls,
    }
}

/// A failed round of `code`, with HTTP `status` and response `body`.
///
/// For every code it builds the code's phrase with the status appended and
/// the body as the detail, so each test names its code directly.
#[must_use]
pub(crate) fn fail(code: ErrorCode, status: u16, body: &str) -> ScriptedReply {
    ScriptedReply::Failure {
        code,
        message: format!("{} (status {status})", phrase(code)),
        detail: Some(body.to_owned()),
    }
}

/// One scripted answer to a round.
#[derive(Clone, Debug)]
pub enum ScriptedReply {
    /// An already validated turn, including mixed or signed output.
    Turn(Box<InferenceResponse>),
    /// A text reply.
    ///
    /// Whitespace-only `content` is an empty reply.
    Text {
        /// The model the completion names as its server.
        model: String,
        /// The reply text.
        content: String,
        /// The backend's stop label, when it supplied one.
        finish_reason: Option<String>,
        /// The reasoning side channel, when the backend supplied one.
        reasoning: Option<String>,
        /// What the backend measured, when it reported anything.
        metrics: Option<Box<InferenceMetrics>>,
    },
    /// A tool-call batch: each call's id, wire name, and parsed arguments.
    ToolCalls {
        /// The model the completion names as its server.
        model: String,
        /// The calls, in batch order.
        calls: Vec<(String, String, Value)>,
    },
    /// A failed round.
    ///
    /// A fresh [`Error`] is built for every answer, and the detail joins its
    /// message only, never its prose.
    Failure {
        /// The failure's code.
        code: ErrorCode,
        /// The failure's message.
        message: String,
        /// The provider text behind the failure, when there is some.
        detail: Option<String>,
    },
}

impl ScriptedReply {
    /// Answers a round with this reply: the answer
    /// [`ScriptedChat::infer_now`] gives.
    pub(crate) fn answer(&self) -> Result<InferenceResponse, Error> {
        match self {
            ScriptedReply::Turn(turn) => Ok(turn.as_ref().clone()),
            ScriptedReply::Text {
                model,
                content,
                finish_reason,
                reasoning,
                metrics,
            } => {
                let reasoning = reasoning.as_deref().filter(|text| !text.trim().is_empty());
                if content.trim().is_empty() {
                    let mut error = Error::empty_reply(reasoning.is_some());
                    if let Some(reason) = finish_reason {
                        error
                            .facts
                            .insert(ErrorFact::FinishReason, Value::from(reason.as_str()));
                    }
                    return Err(error);
                }
                let stop = match finish_reason.as_deref() {
                    Some("stop") | None => InferenceStopReason::Stop,
                    Some("length") => InferenceStopReason::Length,
                    Some("content_filter") => InferenceStopReason::ContentFilter,
                    Some("tool_calls") => InferenceStopReason::ToolCalls,
                    Some(other) => InferenceStopReason::Unknown(other.to_owned()),
                };
                let mut blocks = Vec::new();
                if let Some(text) = reasoning {
                    blocks.push(MessageBlock::new(BlockContent::Reasoning {
                        text: Some(text.to_owned()),
                    }));
                }
                blocks.push(MessageBlock::text(content));
                let mut completion = InferenceResponse::new(
                    model,
                    vec![Message::new(MessageRole::Assistant, blocks)],
                    stop,
                )?;
                if let Some(metrics) = metrics {
                    completion = completion.with_metrics(metrics.as_ref().clone());
                }
                Ok(completion)
            }
            ScriptedReply::ToolCalls { model, calls } => {
                let calls = calls
                    .iter()
                    .map(|(id, name, arguments)| ToolCall::from_parts(id, name, arguments.clone()))
                    .collect::<Result<Vec<_>, _>>()?;
                InferenceResponse::tool_calls(model, calls)
            }
            ScriptedReply::Failure {
                code,
                message,
                detail,
            } => {
                let mut error = Error::from_text(*code, message);
                if let Some(detail) = detail {
                    error.message.push_str(": ");
                    error.message.push_str(detail);
                }
                Err(error)
            }
        }
    }
}

/// What one round's `Chat` effect carried.
#[derive(Clone, Debug)]
pub(crate) struct ScriptedCall {
    /// The conversation the round sent.
    pub(crate) messages: Vec<Message>,
    /// The tools the round advertised, in order.
    pub(crate) tools: Vec<Arc<ToolDescriptor>>,
    /// The settings selected before resolving relative effort or defaults.
    pub(crate) requested: ModelBindingOptions,
    /// The options the round ran under.
    pub(crate) options: InferenceOptions,
    /// The exact model selected by the binding.
    pub(crate) model: ModelId,
}

impl ScriptedCall {
    /// The round's messages as JSON, in the shape each message serializes
    /// to.
    ///
    /// # Panics
    /// When a message does not serialize.
    #[must_use]
    pub(crate) fn messages_json(&self) -> Value {
        serde_json::to_value(&self.messages)
            .unwrap_or_else(|error| panic!("a message serializes to JSON: {error}"))
    }

    /// The wire names of the tools the round advertised, in order.
    #[must_use]
    pub(crate) fn tool_names(&self) -> Vec<String> {
        self.tools
            .iter()
            .map(|tool| tool.effective_wire_name().into_owned())
            .collect()
    }

    /// The round's tools serialized as compact JSON.
    #[must_use]
    pub(crate) fn tools_json(&self) -> String {
        let refs: Vec<&ToolDescriptor> = self.tools.iter().map(Arc::as_ref).collect();
        serde_json::to_string(&refs)
            .unwrap_or_else(|error| panic!("a ToolDescriptor serializes to JSON: {error}"))
    }

    /// The content of every `tool`-role message in this round, in order.
    #[must_use]
    pub(crate) fn tool_contents(&self) -> Vec<String> {
        self.messages
            .iter()
            .filter(|message| message.role() == MessageRole::Tool)
            .map(|message| message.content().to_owned())
            .collect()
    }
}

/// A scripted model that answers rounds from its script in order.
///
/// It answers each round with the next reply, counts the rounds, and
/// records what each carried. A round past the end of the script panics,
/// unless the model was built with [`ScriptedChat::repeating`]. Clones
/// share the script, the count, and the record.
#[derive(Clone, Debug)]
pub struct ScriptedChat {
    replies: Arc<Vec<ScriptedReply>>,
    /// Whether every round gets the one reply, with no end to the script.
    repeat: bool,
    requests: Arc<Mutex<Vec<ScriptedCall>>>,
}

impl ScriptedChat {
    /// A model answering with `replies` in order, one round each.
    ///
    /// An empty list means no round may reach the model.
    #[must_use]
    pub(crate) fn new(replies: Vec<ScriptedReply>) -> ScriptedChat {
        ScriptedChat {
            replies: Arc::new(replies),
            repeat: false,
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// A model answering every round with `reply`, for the bench, whose
    /// iterations each ask a round of one shared model.
    #[must_use]
    pub fn repeating(reply: ScriptedReply) -> ScriptedChat {
        ScriptedChat {
            replies: Arc::new(vec![reply]),
            repeat: true,
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// The number of rounds asked of the script so far.
    #[must_use]
    pub fn call_count(&self) -> usize {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Every recorded round, in the order the rounds arrived.
    #[must_use]
    pub(crate) fn requests(&self) -> Vec<ScriptedCall> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The model each recorded round named, in the order the rounds arrived.
    #[must_use]
    pub(crate) fn requested_models(&self) -> Vec<String> {
        self.requests()
            .iter()
            .map(|body| body.model.name().to_owned())
            .collect()
    }

    /// The most recently recorded round, if any.
    #[must_use]
    pub(crate) fn last_request(&self) -> Option<ScriptedCall> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .last()
            .cloned()
    }

    /// The content of the first message in each recorded round, in arrival
    /// order.
    #[must_use]
    pub(crate) fn user_prompts(&self) -> Vec<String> {
        self.requests()
            .iter()
            .map(|body| body.messages[0].content().to_owned())
            .collect()
    }

    /// The content of every `tool`-role message in the most recently recorded
    /// round, in order.
    ///
    /// # Panics
    /// When no round has been recorded.
    #[must_use]
    #[track_caller]
    pub(crate) fn last_tool_contents(&self) -> Vec<String> {
        self.last_request()
            .unwrap_or_else(|| panic!("the loop sends a closing round"))
            .tool_contents()
    }

    /// The replies of the script that no round has asked for yet; 0 for a
    /// repeating model, whose one reply answers every round.
    #[must_use]
    pub(crate) fn unused_replies(&self) -> usize {
        if self.repeat {
            return 0;
        }
        self.replies.len().saturating_sub(self.call_count())
    }

    /// Answers one round at once.
    ///
    /// It records what the round carried, which counts it, and returns the
    /// completion or the failure.
    ///
    /// # Errors
    /// Rejects invalid settings before counting a call. Returns the scripted
    /// failure, the `EmptyReply` failure for an empty
    /// text reply, and the `InvalidParts` failure for a tool call the
    /// validating constructors refuse.
    ///
    /// # Panics
    /// When the round is past the end of the script, naming the round and
    /// the length of the script.
    pub fn infer_now(
        &self,
        messages: &[Message],
        tools: &[Arc<ToolDescriptor>],
        binding: &ModelBinding,
    ) -> Result<InferenceResponse, Error> {
        let options = binding.effective_options(chat_has_tools(messages, tools))?;
        let index = {
            let mut requests = self.requests.lock().unwrap_or_else(PoisonError::into_inner);
            let index = requests.len();
            requests.push(ScriptedCall {
                messages: messages.to_vec(),
                tools: tools.to_vec(),
                requested: binding.invocation().clone(),
                options,
                model: binding.id().clone(),
            });
            index
        };
        let slot = if self.repeat { 0 } else { index };
        let Some(reply) = self.replies.get(slot) else {
            panic!(
                "the run asked for model round {}, and the chat script holds {} replies",
                index + 1,
                self.replies.len()
            );
        };
        reply.answer()
    }
}

#[cfg(test)]
mod tests {
    use runvil_types::{
        ErrorFact, Message, MessageBlock, MessageRole, ModelBinding, ModelControlSupport, ModelId,
        ToolCall,
    };

    use super::{MOCK_MODEL, ScriptedChat, text};

    #[test]
    fn history_only_tool_rejection_preserves_the_script() {
        let chat = ScriptedChat::new(vec![text("only")]);
        let binding = ModelBinding::new(
            "default",
            "",
            ModelId::new("test", MOCK_MODEL).expect("valid model"),
            runvil_types::ModelBindingOptions::default(),
            None,
        );
        let mut info = binding.render_info();
        info.controls.tools = ModelControlSupport::Unsupported;
        let binding = binding.with_catalog_info(info);
        let call = ToolCall::from_parts("a", "check", serde_json::json!({})).expect("valid call");
        let history = [
            Message::new(MessageRole::Assistant, vec![MessageBlock::tool_call(call)]),
            Message::tool("a", "done"),
        ];
        let error = chat
            .infer_now(&history, &[], &binding)
            .expect_err("history requires tools");
        assert_eq!(error.facts[&ErrorFact::Reason], "unsupported_setting");
        assert_eq!(chat.call_count(), 0);
        assert!(
            chat.infer_now(&[Message::user("hi")], &[], &binding)
                .is_ok()
        );
    }

    #[test]
    #[should_panic(
        expected = "the run asked for model round 2, and the chat script holds 1 replies"
    )]
    fn a_round_after_a_nonempty_script_is_spent_panics() {
        let chat = ScriptedChat::new(vec![text("only")]);
        let binding = ModelBinding::new(
            "default",
            "",
            ModelId::new("test", MOCK_MODEL).expect("valid model"),
            runvil_types::ModelBindingOptions::default(),
            None,
        );
        let first = chat.infer_now(&[], &[], &binding);
        assert!(first.is_ok(), "the script answers round 1: {first:?}");
        // lint-allow(drop-call-result): should_panic test expects infer_now to panic
        let _ = chat.infer_now(&[], &[], &binding);
    }
}
