use crate::{Dialect, NativeStream, encode_request};
use runvil_types::{
    InferenceRequest, InferenceResponse, Message, MessageBlock, MessageRole, ModelId, ToolCall,
};
use serde_json::{Value, json};

pub(crate) fn request(messages: Vec<Message>) -> InferenceRequest {
    InferenceRequest::new(
        ModelId::new("test", "m").unwrap(),
        messages,
        vec![],
        runvil_types::InferenceOptions::default(),
    )
    .unwrap()
}

pub(crate) fn body(dialect: Dialect, messages: Vec<Message>) -> Value {
    encode_request(dialect, &request(messages)).unwrap()
}

pub(crate) fn assistant(blocks: Vec<MessageBlock>) -> Message {
    Message::new(MessageRole::Assistant, blocks)
}

pub(crate) fn call(id: &str, name: &str) -> MessageBlock {
    MessageBlock::tool_call(ToolCall::from_parts(id, name, json!({})).unwrap())
}

pub(crate) fn signed_turn() -> InferenceResponse {
    serde_json::from_str(include_str!(
        "../../../crates/runvil-types/tests/fixtures/signed-turn.json"
    ))
    .unwrap()
}

pub(crate) fn stream(dialect: Dialect) -> NativeStream {
    NativeStream::new(dialect, "claude").unwrap()
}

pub(crate) fn frames(events: &[Value]) -> String {
    events.iter().map(crate::sse::written).collect()
}
