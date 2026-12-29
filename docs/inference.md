# One model turn through a provider endpoint

For model calls without the Harness, import the client and endpoint from `runvil_host::client`. Import `Conversation`, `Projection`, `InferenceRequest`, `InferenceResponse` and `InferenceBroker` from `runvil_context`. Model settings, tool definitions, `TokenUsage` and `Error` come from `runvil_types`. The caller chooses a model, offers tools and authorizes local work. `infer` translates the request, handles streaming and returns a validated turn. The [Harness](../decisions/harness-and-host.md) uses this same API to run prompts.

## Ask a question

Use Anthropic Messages, Gemini, OpenAI Chat Completions or OpenAI Responses. For a compatible server, configure an `Endpoint` with the desired dialect and the API root, such as `http://127.0.0.1:8081/v1`.

| Broker selector | Wire dialect | Path appended to the API root |
|---|---|---|
| `openai/gpt-5.4-mini` | `Dialect::OpenAi` | `/chat/completions` |
| `openai-responses/gpt-5.4-mini` | `Dialect::OpenAiResponses` | `/responses` |

`Model::from_slug("openai/gpt-5.4-mini", key)?` looks up a built-in provider at its usual API root. `openai-responses` names a route, so `from_slug` rejects it. Use `Model::resolve(&endpoints, "openai-responses/gpt-5.4-mini")?` with a configured endpoint list that includes the Responses route. The built-in OpenAI endpoint's `responses_sibling()` shares its credential and API root override. Choose Responses to combine reasoning and function tools on GPT-5.4 mini. Discovery through `fetch_models()` returns one route, while `fetch_route_models()` includes the built-in sibling using the same model list.

`Model::with_endpoint(provider, dialect, root, name, key)?` constructs a fresh model and requires a key. When the name and dialect match a built-in provider, it uses that provider's settings at the supplied root. To choose the settings yourself, pass an explicit `ProviderSpec` to `Model::new(&spec, name, key)?`. For a keyless local server, use `Endpoint::from_provider(Arc::new(spec), None)?` with `Model::from_endpoint`.

Responses streams each request with `store: false`. Use `history.append_exchange(&reply, results)?` to keep reasoning items, message phases and function calls in order. Private items require the original endpoint ID and effective API root. Changing the model on that route is allowed. The provider may discard reasoning after a model switch, edits or compaction. Runvil supports client functions and local history here. Hosted tools, background jobs and server-managed conversations are outside this interface.

Given a configured endpoint and its upstream model name, use the client's exact ID. `ModelId` rejects blank model names and control characters. It preserves spaces in a nonblank name. Options control sampling, output length and thinking. The request selects the model once.

```rust
use runvil_host::client::{Endpoint, Model};
use runvil_types::Error;

async fn ask(endpoint: Endpoint, name: &str) -> Result<String, Error> {
    let model = Model::from_endpoint(endpoint, name)?;
    let reply = model.infer("What is a byte?").await?;
    Ok(reply.visible_text())
}
```

`visible_text()` joins text and refusals in order. `reasoning_content()` reports reasoning separately. Read `stop_reason()` to distinguish a normal answer from a length limit and `usage()` for final token counts. Keep `output()` intact when saving the turn.

`reply.model()` is the local label, normally the requested model name. `reply.reported_model.as_deref()` gives the nonblank name the service reported, if any. `with_model` changes only the label. The reported name is diagnostic and ordinary reply serialization omits it. The journal saves it separately with the answer.

## Send a conversation snapshot

Keep a `Conversation` between turns. `project()` validates the history and returns an immutable `Projection`. Pass `&Projection` to `Model::infer`. Later edits to the conversation leave the snapshot intact.

```rust
use runvil_context::{Conversation, Record};

let mut history = Conversation::default();
history.push(Record::user("What is a byte?"))?;
let sent = history.project()?;
let reply = model.infer(&sent).await?;
history.append_exchange(&reply, Vec::new())?;
history.push(Record::user("How many bits is that?"))?;
let next = history.project()?;
let answer = model.infer(&next).await?;
history.append_exchange(&answer, Vec::new())?;
```

`Record::user` keeps one exact message boundary. Use `Record::exact(item)?` for a `SharedItem` with structured blocks. Put system instructions first. To try a turn before committing it, clone the conversation and edit the branch. Both branches share unchanged payloads.

The `InferCall` builder borrows the snapshot and tool offers. To release either before polling, call `into_future()` explicitly. It validates and serializes the request just as `.await` does. The resulting future owns the prepared turn and reports any preparation error when polled.

```rust
use std::future::IntoFuture;

let sent = history.project()?;
let pending = model.infer(&sent).tools(&tools).into_future();
drop(sent);
drop(tools);
let reply = pending.await?;
```

## Choose reasoning for one request

`Model::infer` checks options against its own model before sending. Use `resolve_for` if you want to inspect the exact selection first, or to pin it across a tool loop. This function prepares a request without contacting the provider:

```rust
use runvil_context::InferenceRequest;
use runvil_host::client::Model;
use runvil_types::{Error, InferenceOptions, ThinkingEffort};
use std::num::NonZeroU32;

fn review(client: &Model, text: &str, cap: NonZeroU32) -> Result<InferenceRequest, Error> {
    let options = InferenceOptions::default()
        .with_effort(ThinkingEffort::Highest)
        .with_max_tokens(cap);
    InferenceRequest::prompt(client.model_id().clone(), text)
        .with_options(options)
        .resolve_for(client.model_info())
}
```

`request.requested_options().effort` keeps `Highest`; `request.options().effort` holds the model's actual level, such as `high` for Gemini Carbon or `xhigh` for Neon. `Lowest` also selects an active level. Strings such as `"max"` are literal. `ThinkingRequest::Disabled` requests off, while `minimal` allows reasoning. Omit the choice to leave it to the provider. On a model that defaults to off, `default_effort` can describe the active level used when explicitly enabled.

Use `ThinkingEffort::Highest` or `ThinkingEffort::Lowest` for a relative selection. `ThinkingEffort::Exact` needs a nonempty level without whitespace or control characters. Serialization rejects the reserved names `highest`, `lowest`, `off` and `none` as exact levels.

Use `with_thinking_budget(tokens)` for a positive native reasoning allowance. Only combine it with effort when the deployment honors both. A budget is neither an exact count nor a spending guarantee. `with_max_tokens(cap)` sets a separate per-call generation limit that includes reasoning where counted. For example, an Opus 4.6 manual budget of 4096 needs a cap above 4096. Opus 4.7 accepts adaptive thinking and rejects manual budgets. OpenAI Chat Completions sends `max_completion_tokens` to first-party OpenAI. Other Chat Completions deployments keep `max_tokens`.

If a task permits `high` instead of `xhigh`, retry only selection. `Error::is_unsupported_effort()` distinguishes a missing literal level from a model without named levels, unknown capabilities, conflicting controls or a different rejected setting.

```rust
use runvil_context::InferenceRequest;
use runvil_host::client::Model;
use runvil_types::{Error, InferenceOptions};

fn preferred(client: &Model, text: &str) -> Result<InferenceRequest, Error> {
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

For an ongoing exchange use `request.clone().with_messages(history.project()?)?` to retain the frozen selection. Direct dispatch checks the identity, provider, workload, reasoning settings, limits, sampling, media and tool capabilities. A changed description or voice list is harmless. To target another deployment, start a new request or supply fresh options before changing the model. This selection belongs to the direct request. A journaled run resolves the role again for live work.

Tool compatibility depends on the API. For example, GPT-5.4 mini accepts `xhigh` for a text review, but OpenAI Chat Completions requires reasoning off when using function tools. Use `ThinkingRequest::Disabled` for that exchange if the task permits it. Runvil reports `conflicting_settings` before dispatch instead of silently changing the requested effort.

For Gemini, inline tool parameter schemas that refer to local `$defs`. The encoder strips `$defs` and rejects references into them before dispatch with `tool_schema_invalid`, reason `unsupported_reference`, and the tool name. Property names and literal values such as examples and defaults keep their original spelling.

## Supply deployment facts

`client.model_info()` and a configured broker's local catalog use reviewed profiles keyed by provider, API and exact upstream ID. `Client::fetch_models()` and `Client::fetch_route_models()` are explicit discovery; they return a complete listing or fail with `MalformedResponse` on incomplete pagination, unsupported continuation hints, wrong-dialect envelopes, or duplicate model identities. Install a matching verified snapshot with `Client::model_from_info`, `Model::with_model_info` or `BrokerConfig::with_model_info`. Provider listings can omit fields or describe models your account cannot call. Unknown models still accept plain requests.

`Endpoint::encode_request` and `Endpoint::encode_parts` both validate history and tool offers before checking the profile and resolving reasoning settings. For example, OpenAI Chat Completions omits `reasoning_effort` for a model that never thinks and sends `"none"` to switch a reasoning model off. The generic `encode_for_provider` uses the built-in profile.

Anthropic Messages requires `max_tokens`. If you omit it, the client uses the deployment default (4096 tokens unless configured otherwise), bounded by `max_output`. With a 1024-token output limit and the standard default, the client sends 1024. An explicit 1025 fails before dispatch.

Use `Model::with_context_window(limit)` and `Model::with_max_output(limit)` for local limits. `with_max_output` sets the model's local output ceiling used to validate requests and compute defaults; `InferenceOptions::with_max_tokens` sets the maximum requested for one particular answer. Changing a local limit on a `Model` always recalculates from the underlying deployment description, and `BrokerPool::prepare` compares both the underlying description and local limits when deciding whether to reuse a broker. On `BrokerConfig` pass the model ID before the limit.

Only after verifying both values of `chat_template_kwargs.enable_thinking` for a particular local template, set `info.thinking = Some(ThinkingSupport::Switchable)` and `info.controls.verified_template_switch = true` on that model's installed snapshot. Discovery alone cannot enable this. Recheck after changing the deployment.

## Check the input budget

An Unsloth deployment loaded at 32768 tokens has that window even if the model supports a million. For a shared window, a requested output cap of 8192 leaves at most 24576 input tokens. `runvil_context::TokenBudget::new(model.model_info(), request.options().max_tokens).input_limit()` reserves output once and applies any separate input ceiling. Independent input windows keep their input allowance. Omitted output caps can use a planning estimate. `None` means unknown capacity and `Some(0)` means exhausted. Cached input still takes space.

The Engine prechecks and compacts `models.loop` conversations. Standalone Rust requests and Lua `models.infer` leave input sizing to the caller and provider. In Rust, check `sent.precheck(model.model_id(), budget, None)` before sending the same snapshot. An exact fit passes. After a reply, `sent.anchor(model.model_id(), &reply)` lets the next check reuse reported usage when the deployment and prefix still match. `budget.tool_reply_bytes(&sent, &reply)` gives a per-result allowance. Check again after appending the results.

For automatic compaction, inspect `sent.admission(...)`: `Fit` can proceed, `Soft` signals a chance to compact early and `Hard` means the input exceeds the allowance. `sent.compact(budget)` can return a rewrite, a summary plan requiring a separate model call, or `Unchanged`. Apply a rewrite with `history.apply(rewrite)` and project again. If the history changed during summarization, replan from the new snapshot. Stop on overflow if the rewrite cannot shrink the input.

## Show progress and handle interruption

Use `model.infer(prompt).on_event(sink).await?` or pass `Some(sink)` to `InferenceBroker::infer` to receive indexed `StreamEvent` previews. The [streaming example](../crates-host/host-client/examples/chat.rs) uses `event.into_delta()` to show progress as text arrives and prints the validated answer once. Return promptly from the callback. Dropping the future ends callbacks.

For Responses, Anthropic and Gemini streams, the event size limit applies to the current unfinished event. If a chunk ends partway through a UTF-8 character, its bytes count toward the event where the character starts, even when the same chunk finishes an earlier event.

`infer` waits for the entire HTTP response body, even after the model finishes generating text. Gemini can report token counts in a later message. Chat Completions permits comments after `[DONE]` but rejects further data. The byte limit and per-receive timeout apply through the end of the body.

Wait for `infer` to succeed before acting, even if an argument fragment parses or a block has ended. With or without previews, the direct client returns validated `output()` and skips raw request and response capture. An interrupted stream fails the turn. Discard the previews and keep the previous history.

For `ErrorCode::Timeout`, display `error.prose` and check `error.facts.get(&ErrorFact::Reason)` if the application needs the phase. `inference_headers` means the client was waiting for response headers, `inference_error_body` means it was reading an HTTP error, and `inference_reply_body` means it was reading an accepted reply. The provider may already have processed the request. The client can retry transient HTTP refusals before accepting a stream. It never resubmits an accepted stream, even with previews turned off.

A `RateLimited` error can reach you immediately if the provider asks you to wait longer than 65 seconds. A hard quota, including a zero limit, gives `QuotaExhausted` even when the provider also suggests a short retry delay. Actual HTTP 401 and 403 responses from both model listing and inference fail immediately without reading the body and report the status through `Error::provider_rejection_status()` (synthetic errors inside an HTTP 200 stream leave it empty).

Keep one `BrokerPool` across runs to share direct limits by service, port and credential, including across different models. A 429, 503 or 529 can delay sibling requests even if the rejection body exceeds the size cap, times out or you cancel the read. The clients apply the delay from the headers as soon as they arrive.

## Continue a tool turn

With an owned `InferenceRequest` and a concrete `Model`, call the trait method explicitly. The shorter `model.infer(...)` takes prompt text or a borrowed projection.

```rust
use runvil_context::InferenceBroker;

let reply = InferenceBroker::infer(&model, request, Some(sink)).await?;
```

With `&dyn InferenceBroker`, call `broker.infer(request, None)` directly to wait for the validated turn without previews.

This example allows one local operation with empty arguments. Start a `Conversation` with `history.push(Record::user("Which build is running?"))?` and pass a `ToolOffer` named `build_id` with an empty-object input schema. Call `step` again with the same history and tools when it returns `None`, up to the application's round limit.

```rust
use runvil_context::{Conversation, InferenceBroker, InferenceRequest};
use runvil_types::{Error, ModelId, ToolOffer, ToolReply};

async fn step(
    broker: &dyn InferenceBroker,
    model: &ModelId,
    history: &mut Conversation,
    tools: &[ToolOffer],
) -> Result<Option<String>, Error> {
    let request = InferenceRequest::new(
        model.clone(), history.project()?, tools.to_vec(), Default::default(),
    )?;
    let reply = broker.infer(request, None).await?;
    let calls = reply.pending_calls();
    let done = calls.is_empty();
    let results = calls.into_iter().map(|call| {
        if call.name() == "build_id" && call.arguments().is_empty()
            && tools.iter().any(|tool| tool.name == call.name())
        {
            ToolReply::text(call, env!("CARGO_PKG_VERSION"))
        } else {
            ToolReply::error(call, "Expected the offered build_id tool with no arguments")
        }
    }).collect();
    history.append_exchange(&reply, results)?;
    Ok(done.then(|| reply.visible_text()))
}
```

Text can accompany calls. `pending_calls()` lists only client work. `append_exchange` checks for one `ToolReply` per pending ID, orders parallel replies by call order and places them after the complete assistant output. This preserves provider work, signatures (even on empty thinking blocks) and tool failures. If validation fails, the conversation stays unchanged but the call consumes the replies. Recover results from the application's activity log before retrying to avoid executing a tool twice.

Send the full projection each turn. A route that cannot preserve required replay data fails before the upstream request.

Runvil uses `tool_reply` for both the message block (`BlockContent::ToolReply`) and the stream block kind (`StreamBlockKind::ToolReply`). The reply's `call_id` identifies the original call. Anthropic Messages uses its own spelling, `tool_result` with `tool_use_id`.

## Restore a journaled run

With a ready broker, use `session.setup(broker, timer)` for a start, resume or fork. For offline playback, `session.setup(Arc::new(runvil_context::OfflineBroker), timer)` can replay recorded model calls. The session supplies the recorder and history.

To defer opening a broker, supply `services` as an `Arc<dyn runvil_harness::harness::LiveServices>`. This example uses the same services for fresh discovery and for live tools and renders:

```rust
let setup = if session.replay_ready()? {
    session.setup_deferred(services, timer)?
} else {
    let broker = services.resolve_broker().await?;
    session.setup(broker, timer).live_services(services)
};
let report = runvil_harness::Harness::new(host, prompt, setup).run().await?;
let text = report.result?;
```

`replay_ready()` checks saved startup settings and prepared Packs. A resume can be ready before the first record, including a stop at that point. Fresh runs, forks at record zero and resumes interrupted before preparation need a ready broker. `session.replayed().await` answers a different question: whether the recorded entries and stops matched.

Replay returns the recorded result of each `models.available()` query. New queries after each task's cutoff read the current local catalog from `LiveServices::local_models()` or `InferenceBroker::local_catalog()`. Both default to an empty catalog. Keep credential lookup and network discovery out of these reads.

The Harness reuses recorded decisions and answers. Once the prefix and stops match, the first live render or model round uses the ready broker or awaits `services.resolve_broker()`. Live work shares that broker and its catalog. The Harness binds each role to its current model, including for an unanswered request at the cutoff. A catalog handle keeps the exact model Lua selected. The current model must support the role requirements, requested options and tools. A loop request must fit its current input allowance.

New requests can send earlier conversation content to the current provider. The direct client checks signed blocks and private data against the current route before sending. To identify a live attempt, inspect the answer's `attribution` for `provider`, `requested_model`, optional `reported_model` and `status`. A copied request can predate the provider change. See [journal setup](../decisions/harness-and-host.md#a-journal-session-uses-the-ordinary-harness).
