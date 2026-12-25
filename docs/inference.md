# One model turn, direct or through the Gateway

Use `runvil-client` on its own for model calls. The caller chooses a model, offers tools and authorizes local work. `infer` translates the request, handles streaming and returns a validated turn. The [Harness](../crates-client/harness-client/README.md) uses this same API to run prompts.

## Ask a question

Given a configured endpoint and its upstream model name, use the client's exact ID. Options control sampling, output length and thinking. The request selects the model once.

```rust
use runvil_client::{DirectClient, Endpoint, Error, InferenceBroker, InferenceRequest};

async fn ask(endpoint: Endpoint, name: &str) -> Result<String, Error> {
    let client = DirectClient::from_endpoint(endpoint, name)?;
    let request = InferenceRequest::prompt(client.model_id().clone(), "What is a byte?");
    let reply = client.infer(request, None).await?;
    Ok(reply.visible_text())
}
```

`visible_text()` joins text and refusals in order. `reasoning_content()` reports reasoning separately. Read `stop_reason()` to distinguish a normal answer from a length limit and `usage()` for final token counts. Keep `output()` intact when saving the turn.

## Show progress and handle interruption

Pass `Some(sink)` instead of `None` to receive indexed `InferenceEvent` previews. The [streaming example](../crates-client/runvil-client/examples/chat.rs) uses `event.into_delta()` to show progress as text arrives and prints the validated answer once. Return promptly from the callback. Dropping the future ends callbacks.

Wait for `infer` to succeed before acting, even if an argument fragment parses or a block has ended. An interrupted stream fails the turn. Discard the previews and keep the previous history. The clients can retry transient HTTP refusals before accepting a stream. They never resubmit a partial stream, even with `None`.

## Continue a tool turn on either route

For a fresh Gateway conversation, set `RUNVIL_GATEWAY_URL` to the API root including `/v1` and `RUNVIL_GATEWAY_API_KEY` to the Gateway key (optional on loopback). Use `Gateway::find_env()?.client()` and `ModelId::gateway(name)?` with a public name from `client.fetch_models().await?`. Pass those in place of the direct client and its ID. The loop stays the same.

This example allows one local operation with empty arguments. Start `history` with `vec![Message::user("Which build is running?")]` and offer a `ToolDefinition` named `build_id` with an empty-object input schema. Call `step` again with the same history and tools when it returns `None`, up to the application's round limit.

```rust
use runvil_client::{
    Error, InferenceBroker, InferenceRequest, Message, ModelId, ToolDefinition, ToolResult,
};

async fn step(
    broker: &dyn InferenceBroker,
    model: &ModelId,
    history: &mut Vec<Message>,
    tools: &[ToolDefinition],
) -> Result<Option<String>, Error> {
    let request = InferenceRequest::new(
        model.clone(), history.clone(), tools.to_vec(), Default::default(),
    )?;
    let reply = broker.infer(request, None).await?;
    let calls = reply.pending_calls();
    let done = calls.is_empty();
    let results = calls.into_iter().map(|call| {
        if call.name() == "build_id" && call.arguments().is_empty()
            && tools.iter().any(|tool| tool.name == call.name())
        {
            ToolResult::text(call, env!("CARGO_PKG_VERSION"))
        } else {
            ToolResult::error(call, "Expected the offered build_id tool with no arguments")
        }
    }).collect();
    history.extend(reply.exchange(results)?);
    Ok(done.then(|| reply.visible_text()))
}
```

Text can accompany calls. `pending_calls()` lists only client work. `exchange` checks one result per pending ID, orders parallel results by call order and places them after the complete assistant output. This preserves provider work, signatures (even on empty thinking blocks) and tool failures. Send the full history each turn. A route that cannot preserve required replay data fails before the upstream request.

## Restore a journaled run

Use `session.setup_deferred(services, timer)?` for a resume, even before the first record, or a fork with a recorded prefix. The journal restores the catalog and roles. A fresh run or a fork at record zero needs `session.setup(broker, timer)?` for discovery. `session.recorded_models()?` distinguishes a saved configuration from fresh discovery.

Implement `runvil::harness::LiveServices::resolve_broker(&ModelId)` to check the saved deployment and return the actual `Arc<dyn InferenceBroker>` for that ID. The Harness waits for replay and binding before resolving a live round. Recorded answers, stops and replay mismatches skip lookup. Failure or cancellation during lookup prevents inference. See [journal setup](../decisions/harness-and-host.md#a-journal-session-uses-the-ordinary-harness).

## Gateway wire contract

Use `runvil_client::gateway_protocol` for both ends. Send `POST /v1/infer` with `Content-Type: application/json`, `Accept: text/event-stream` and, for a keyed Gateway, `Authorization: Bearer <key>`. The request and **each** SSE frame have a top-level `version` equal to the string `"1"`. The request fields are inline:

```json
{
  "version": "1",
  "model": "assistant",
  "messages": [{"role": "user", "blocks": [{"type": "text", "text": "Which build is running?"}]}],
  "tools": [{"name": "build_id", "description": "Read the build version", "input_schema": {"type": "object", "properties": {}, "additionalProperties": false}}],
  "options": {"temperature": 0.0, "max_tokens": 512, "thinking": {"type": "disabled"}}
}
```

- `model` is the public catalog name. `encode_request` requires a Gateway ID. Bound the body before `decode_request`, authorize the selector, then use `request.with_model(deployment_id)` for upstream inference. Use `reply.with_model(public_name)?` before encoding the response.
- `messages` is ordered. Each message has `role` and nonempty `blocks`. `system`, `user` and `assistant` accept `text` with `text` and optional `citations` (objects with `url` and optional `title`). Users and assistants also accept `image` and `document` with `url`. Assistant blocks also include `reasoning` with optional `text`, `refusal` with `text`, `tool_call` and `opaque`.
- A `tool_call` has `id`, `name`, object `arguments` and `executor` (`client` or `provider`). IDs are unique within a turn. After the assistant output, answer each client call once with a `tool` message containing a `tool_result` block: `{"type":"tool_result","call_id":"c1","content":[{"type":"text","text":"0.3.0"}],"is_error":false}`. `content` is a nonempty list of text or image parts.
- A message or block can have `replay` with `provider`, `format` and `payload`. An `opaque` block has those fields directly. Preserve their positions and distinguish missing reasoning text from `""`. The provider checks format, placement and the 1 MiB limit per private payload.
- Omit empty `tools` and default `options`. Each tool has a unique wire `name`, optional `description` and object `input_schema`. Options are optional individually: `temperature` from 0 to 2, positive `max_tokens` and `thinking` with `type` equal to `enabled`, `disabled` or `adaptive`.

Respond with UTF-8 `text/event-stream`, even when the caller skips previews. Send zero or more `event` frames, exactly one `response` or `error` frame, then end the HTTP body. Each `data:` line below ends with a blank line, including the last.

```text
data: {"version":"1","type":"event","event":{"type":"block_delta","at":{"message":0,"block":0},"piece":{"text":"Checking."}}}

data: {"version":"1","type":"event","event":{"type":"argument_delta","at":{"message":0,"block":1},"fragment":"{}"}}

data: {"version":"1","type":"response","response":{"model":"assistant","output":[{"role":"assistant","blocks":[{"type":"text","text":"Checking."},{"type":"tool_call","id":"c1","name":"build_id","arguments":{},"executor":"client"}]}],"stop_reason":"tool_calls","usage":{"prompt_tokens":22,"completion_tokens":8,"total_tokens":30}}}

```

An error replaces the response:

```text
data: {"version":"1","type":"error","code":"empty_reply","finish_reason":"stop"}

```

- `event` uses zero-based positions. `message_start` has `index` and `role`, `message_end` has `index`. Block events use `at` as above: `block_start` adds `kind`, `block_delta` adds `piece` (`text` or `reasoning`), `argument_delta` adds `fragment`, and `block_end` closes the block. A `usage` event puts token counts beside `type`. Treat it as a snapshot. Count only final usage.
- `response.model` must match the requested selector. `output` is a nonempty array of assistant messages. `stop_reason` is `"stop"`, `"tool_calls"`, `"length"`, `"content_filter"` or `{"unknown":"provider label"}`. Calls require `stop` or `tool_calls`, and `tool_calls` requires a call. Optional `usage` has the three counts shown and optional `cached_tokens` and `reasoning_tokens`.
- `error` sends a stable model `ErrorCode` tag or `invalid_value` and optional `finish_reason`. The encoder maps other failures to `server_error`. Keep provider diagnostics, credentials, deployment details, round IDs, callbacks, timings and debug captures local.

Success requires the validated final response **and clean EOF**. A missing final frame, unfinished frame, extra data frame after the response, wrong model, unknown version or broken connection fails the turn. An error frame fails immediately. The Gateway protocol uses neither a `[DONE]` marker nor a fallback to Chat Completions.

## Deployment order

1. **Gateway repository:** Deploy `POST /v1/infer` alongside `/v1/chat/completions` for compatibility. Check the public selector, delegate to the native client and use the shared frame encoders. Verify a signed mixed reply and its next upstream request against direct inference. A Core loopback test checks the contract, not the deployed server.
2. **Agent repository:** After the dual-route Gateway ships, update the Core pin. Use deferred setup for saved models. Replace the `Services` broker and prepare-then-fetch handoff with a resolver returning the broker from `BrokerPool::prepare` or `Gateway::client`. Share a credential snapshot per run and initialization for concurrent requests to the same model. Keep Plugin activation and tool and render preparation independent. Verify direct and Gateway deployment mismatches fail before inference.
