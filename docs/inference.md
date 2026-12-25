# One model turn, direct or through the Gateway

Use `runvil-client` on its own for model calls. The caller chooses a model, offers tools and authorizes local work. `infer` translates the request, handles streaming and returns a validated turn. The [Harness](../crates-client/harness-client/README.md) uses this same API to run prompts.

## Ask a question

Given a configured endpoint and its upstream model name, use the client's exact ID. `ModelId` rejects blank model names and control characters. It preserves spaces in a nonblank name. Options control sampling, output length and thinking. The request selects the model once.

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

## Choose reasoning for one request

`DirectClient::infer` checks options against its own model before sending. Use `resolve_for` if you want to inspect the exact selection first, or to pin it across a tool loop. This function prepares a request without contacting the provider:

```rust
use runvil_client::{DirectClient, Effort, Error, InferenceOptions, InferenceRequest};
use std::num::NonZeroU32;

fn review(client: &DirectClient, text: &str, cap: NonZeroU32) -> Result<InferenceRequest, Error> {
    let options = InferenceOptions::default()
        .with_effort(Effort::Highest)
        .with_max_tokens(cap);
    InferenceRequest::prompt(client.model_id().clone(), text)
        .with_options(options)
        .resolve_for(client.model_info())
}
```

`request.requested_options().effort` keeps `Highest`; `request.options().effort` holds the model's actual level, such as `high` for Gemini Carbon or `xhigh` for Neon. `Lowest` also selects an active level. Strings such as `"max"` are literal. `Thinking::Disabled` requests off, while `minimal` allows reasoning. Omit the choice to leave it to the provider. On a model that defaults to off, `default_effort` can describe the active level used when explicitly enabled.

Use `Effort::Highest` or `Effort::Lowest` for a relative selection. `Effort::Exact` needs a nonempty level without whitespace or control characters. Serialization rejects the reserved names `highest`, `lowest`, `off` and `none` as exact levels.

Use `with_thinking_budget(tokens)` for a positive native reasoning allowance. Only combine it with effort when the deployment honors both. A budget is neither an exact count nor a spending guarantee. `with_max_tokens(cap)` sets a separate per-call generation limit that includes reasoning where counted. For example, an Opus 4.6 manual budget of 4096 needs a cap above 4096. Opus 4.7 accepts adaptive thinking and rejects manual budgets. OpenAI Chat Completions sends `max_completion_tokens` to first-party OpenAI. Other Chat Completions deployments keep `max_tokens`.

If a task permits `high` instead of `xhigh`, retry only selection. `Error::is_unsupported_effort()` distinguishes a missing literal level from a model without named levels, unknown capabilities, conflicting controls or a different rejected setting.

```rust
use runvil_client::{DirectClient, Error, InferenceOptions, InferenceRequest};

fn preferred(client: &DirectClient, text: &str) -> Result<InferenceRequest, Error> {
    let select = |level: &str| {
        InferenceRequest::prompt(client.model_id().clone(), text)
            .with_options(InferenceOptions::default().with_effort(level))
            .resolve_for(client.model_info())
    };
    match select("xhigh") {
        Err(error) if error.is_unsupported_effort() => select("high"),
        result => result,
    }
}
```

For an ongoing exchange use `request.clone().with_messages(history)?` to retain the frozen selection. Direct dispatch checks the identity, provider, workload, reasoning settings, limits, sampling, media and tool capabilities. A changed description or voice list is harmless. To target another deployment, start a new request or supply fresh options before changing the model. In a journaled run the catalog is frozen. Restore the original deployment or start a fresh run; selecting the role again reads the same saved catalog.

Tool compatibility depends on the API. For example, GPT-5.4 mini accepts `xhigh` for a text review, but OpenAI Chat Completions requires reasoning off when using function tools. Use `Thinking::Disabled` for that exchange if the task permits it. Runvil reports `conflicting_settings` before dispatch instead of silently changing the requested effort.

For Gemini, inline tool parameter schemas that refer to local `$defs`. The encoder strips `$defs` and rejects references into them before dispatch with `tool_schema_invalid`, reason `unsupported_reference`, and the tool name. Property names and literal values such as examples and defaults keep their original spelling.

## Supply deployment facts

`client.model_info()` and a configured broker's local catalog use reviewed profiles keyed by provider, API and exact upstream ID. `fetch_models()` is explicit discovery. Install a matching verified snapshot with `DirectClient::with_model_info` or `BrokerConfig::with_model_info`. Provider listings can omit fields or describe models your account cannot call. Unknown models still accept plain requests.

`Endpoint::encode_request` uses the verified thinking mode and default for that deployment. For example, OpenAI Chat Completions omits `reasoning_effort` for a model that never thinks and sends `"none"` to switch a reasoning model off. The generic `encode_for_provider` uses the built-in profile.

Anthropic Messages requires `max_tokens`. If you omit it, the client uses the deployment default (4096 tokens unless configured otherwise), bounded by `max_output`. With a 1024-token output limit and the standard default, the client sends 1024. An explicit 1025 fails before dispatch.

Use `DirectClient::with_context_window(limit)` and `DirectClient::with_max_output(limit)` for local limits. On `BrokerConfig` pass the model ID before the limit. An Unsloth deployment loaded at 32768 tokens has that window even if the model supports a million. For a shared window, a requested output cap of 8192 leaves at most 24576 input tokens. `info.input_limit(request.options().max_tokens)` also accounts for separate input limits. Independent input windows keep their input allowance. Omitted output caps can use a planning estimate. Cached input still takes space. The Engine prechecks and compacts `models.loop` conversations. Standalone Rust requests and Lua `models.infer` leave input sizing to the caller and provider.

Only after verifying both values of `chat_template_kwargs.enable_thinking` for a particular local template, set `info.thinking = Some(ThinkingMode::Switchable)` and `info.controls.verified_template_switch = true` on that model's installed snapshot. Discovery alone cannot enable this. Recheck after changing the deployment.

## Show progress and handle interruption

Pass `Some(sink)` instead of `None` to receive indexed `InferenceEvent` previews. The [streaming example](../crates-client/runvil-client/examples/chat.rs) uses `event.into_delta()` to show progress as text arrives and prints the validated answer once. Return promptly from the callback. Dropping the future ends callbacks.

For Anthropic and Gemini streams, the event size limit applies to the current unfinished event. If a chunk ends partway through a UTF-8 character, its bytes count toward the event where the character starts, even when the same chunk finishes an earlier event.

Wait for `infer` to succeed before acting, even if an argument fragment parses or a block has ended. An interrupted stream fails the turn. Discard the previews and keep the previous history. The clients can retry transient HTTP refusals before accepting a stream. They never resubmit a partial stream, even with `None`.

A `RateLimited` error can reach you immediately if the provider asks you to wait longer than 65 seconds. A hard quota, including a zero limit, gives `QuotaExhausted` even when the provider also suggests a short retry delay.

Clone a `GatewayClient` to share rate limits by model name. Keep one `BrokerPool` across runs to share direct limits by service, port and credential, including across different models. A 429, 503 or 529 can delay sibling requests even if the rejection body exceeds the size cap, times out or you cancel the read. The clients apply the delay from the headers as soon as they arrive.

## Continue a tool turn on either route

For a fresh Gateway conversation, set `RUNVIL_GATEWAY_URL` to the API root including `/v1` and `RUNVIL_GATEWAY_API_KEY` to the Gateway key (optional on loopback). Use `Gateway::find_env()?.client()` and `ModelId::gateway(name)?` with a public name from the inference catalog, `client.models().await?`. Pass those in place of the direct client and its ID. The loop stays the same.

Gateway discovery uses `GET /v1/models`. Use `client.fetch_models().await?` for the full listing, including entries that omit `context` or `thinking`. The `InferenceBroker::models` catalog skips entries that omit `context`, even if marked `chat`. For each remaining entry it requires a positive `context` and an explicit `thinking` mode. Inference uses `POST /v1/infer`.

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

Use `session.recorded_models()?` to choose setup. `Some` means the journal can restore the catalog and roles, so `session.setup_deferred(services, timer)?` can wait to open a connection. `None` means discovery needs `session.setup(broker, timer)?` with a ready broker. This includes fresh runs, forks at record zero and resumes interrupted before the journal saved the models.

The journal saves models before the first record. A resume at record zero can fall on either side of that save. `session.replayed().await` reports whether the recorded entries and stops matched. An empty prefix with no stops settles even before startup.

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

- `model` is the public catalog name. `encode_request` requires a Gateway ID. Bound the body before `decode_request`, authorize the selector, then use `request.with_model(deployment_id)?` for upstream inference. Use `reply.with_model(public_name)?` before encoding the response.
- `messages` is ordered. Each message has `role` and nonempty `blocks`. `system`, `user` and `assistant` accept `text` with `text` and optional `citations` (objects with `url` and optional `title`). Users and assistants also accept `image` and `document` with `url`. Assistant blocks also include `reasoning` with optional `text`, `refusal` with `text`, `tool_call` and `opaque`.
- A `tool_call` has `id`, `name`, object `arguments` and `executor` (`client` or `provider`). IDs are unique within a turn. After the assistant output, answer each client call once with a `tool` message containing a `tool_result` block: `{"type":"tool_result","call_id":"c1","content":[{"type":"text","text":"0.3.0"}],"is_error":false}`. `content` is a nonempty list of text or image parts.
- A message or block can have `replay` with `provider`, `format` and `payload`. An `opaque` block has those fields directly. Preserve their positions and distinguish missing reasoning text from `""`. The provider checks format, placement and the 1 MiB limit per private payload.
- Omit empty `tools` and default `options`. Each tool has a unique wire `name`, optional `description` and object `input_schema`. Options are optional individually: `temperature` from 0 to 2, positive `max_tokens`, `thinking` with `type` equal to `enabled`, `disabled` or `adaptive`, a named `effort` and positive `thinking_budget`. Resolved requests send effective options. Local catalog snapshots and the original relative selection stay with the caller.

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

## Deployment

Direct Agent runs use the client in-process and can ship independently. Only Hosts selecting the optional Gateway need a server that implements `POST /v1/infer`. A server can offer `/v1/chat/completions` alongside it for other clients. Core tests the native contract against a loopback server.
