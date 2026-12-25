---
name: Native OpenAI Responses inference
overview: Add an opt-in Responses dialect to direct inference. Keep conversation history in Runvil and prove that streaming, tool execution and offline replay preserve the same ordered turn.
todos:
  - id: decoder
    content: Establish buffered and SSE fixtures, preserve multiple output messages and handle nullable provider errors.
    status: pending
  - id: routing
    content: Derive both first-party routes from one credential and resolve reasoning controls per deployment.
    status: pending
  - id: codec
    content: Translate complete turns, bind private replay to its originating endpoint and validate function calls.
    status: pending
  - id: streaming
    content: Connect DirectClient to NativeStream, verify operation without callbacks and protect private data in diagnostics.
    status: pending
  - id: continuation
    content: Verify termination, tool continuation, edited histories, endpoint changes and offline replay through the Engine and Harness.
    status: pending
  - id: verification
    content: Document endpoint selection and limitations, check public surfaces and run workspace verification.
    status: pending
  - id: agent-follow-up
    content: After Core, expose both model selectors in runvil-agent discovery and accept the Responses dialect in the CLI.
    status: pending
isProject: false
---

# Native OpenAI Responses inference

## Outcome

Sections 1–6 cover `runvil-core` and define its acceptance criteria. The dependent `runvil-agent` follow-up has its own acceptance test and can ship separately.

A Host can run the same prompt against Chat Completions and Responses by selecting different endpoints. A Responses turn can contain reasoning, multiple function calls and assistant text. The Harness executes each complete client call once. The next request carries the original ordered output and matching tool results. A recorded run replays without an OpenAI connection.

Keep `InferenceBroker`, `InferenceRequest`, `InferenceResponse`, the Lua `messages` API and `models.loop` as the application contract. The existing [messages and blocks](../crates/runvil-types/src/message.rs) hold ordered content and private provider data. The [reply](../crates/runvil-types/src/reply.rs) already validates multiple assistant messages and distinguishes client work through `pending_calls()`. Add the dialect at the direct client boundary. This fits the [Gateway retirement plan](2026-12-25-1-retire-gateway.plan.md).

Use `store: false` and send the history selected by Runvil on every round. This lets edits, compaction and recorded requests determine what the model sees. Defer server-managed conversations, `previous_response_id`, background jobs, hosted tools, remote MCP, new structured output controls and a separate developer role. Keep existing Pack tools under Harness control.

## 1. Preserve multiple output messages in the decoder

Start with paired buffered JSON and SSE fixtures for the same turn. Include reasoning with an empty summary, two interleaved function calls and a message with multiple content parts. Give each item a distinct ID. Include a message phase, separate call IDs, usage and a successful terminal object with `"error": null`.

The public reply already holds multiple messages. In [translate.rs](../crates-client/runvil-providers/src/translate.rs), the internal `Turn` holds one list of blocks, `index()` always uses message zero and `NativeStream::finish` wraps all blocks in one assistant message.

- Give Responses a private accumulator behind `NativeStream`. Keep the existing single-message path for Anthropic and Gemini. Let the Responses decoder report terminal state to `finished()` and return its ordered messages through `finish()`. Preserve the existing failure state and trailing-frame checks.
- Map each supported output item to its own assistant message. Index content blocks within that message. All previews for a given block must point to its final `BlockIndex`, including when argument deltas interleave. Map multiple summary parts to the same reasoning block in order.
- Fix `check_error` so a missing or null `error` permits further validation. Classify a populated error object and reject malformed non-null values. Validate the response status independently, including when the SSE envelope contains a nested response. A failed status with a null error must still fail.

**Pass condition.** Test the accumulator with distinct message indices and multiple blocks in one message. Cover absent, null, populated and malformed errors in buffered and terminal fixtures. Retain the existing Anthropic and Gemini output, preview indices and failure behavior. Reuse the paired fixtures for the codec and transport tests below.

## 2. Select the protocol explicitly

- Add `Dialect::OpenAiResponses` in [catalog.rs](../crates-client/runvil-providers/src/catalog.rs). Use `openai-responses` for both Serde and `as_str()`. The existing lowercase rename rule needs an explicit override for this spelling. Keep `OpenAi` as the Chat Completions default for existing and compatible endpoints.
- In [credential resolution](../crates-client/runvil-keys/src/store.rs), derive the second route when the built-in `openai` entry qualifies for inclusion. Resolve the credential and effective API root once, including overrides. Construct two endpoints with `Endpoint::new` and canonical provider `openai`. The `openai` ID uses Chat Completions and `openai-responses` uses Responses. Keep one credential record. Apply the same missing-key and loopback rules to both routes.
- Reserve `openai-responses` during custom endpoint validation. Reject collisions in saved settings before dispatch. Never share the first-party key with a custom entry. Never select a protocol from a model name or retry on the other protocol.
- Keep [DirectClient::fetch_models](../crates-client/runvil-client/src/direct.rs) scoped to one endpoint. Separate parsing the shared OpenAI model list from applying endpoint IDs, dialect profiles and deployment facts. Provide a way for the Agent to project one discovery result onto both sibling routes before applying either profile. Avoid copying a Chat Completions profile into Responses.
- Fix the custom endpoint round trip in [runvil-keys](../crates-client/runvil-keys/src/endpoints.rs). Today a custom dialect becomes a probe kind and `model_provider()` infers the dialect from that probe. Both OpenAI protocols can discover models through `/models`. Carry the configured inference dialect separately through provider resolution. Preserve the custom endpoint's own credentials.
- In [profiles.rs](../crates-client/runvil-providers/src/profiles.rs), key verified capabilities by provider, dialect and exact model. Share confirmed facts only. Respect deployment overrides and local caps. Reject unsupported explicit controls before dispatch.

**Pass condition.** Use a local server and test credentials. Resolve both built-in routes with a root override. Project one model-list fixture onto both routes and check distinct model IDs and independently resolved options. Remove the key with no environment fallback and confirm neither route retains it. Test a reserved ID collision. Save and reload two custom endpoints using the same discovery method and verify each retains its own dialect and credentials. A missing dialect still selects Chat Completions.

## 3. Translate a complete turn in both directions

Add a Responses encoder and a single complete-response decoder beside the Anthropic and Gemini adapters in [runvil-providers](../crates-client/runvil-providers/src/). Both buffered JSON and the nested terminal SSE response use that decoder. Set `stream: true` and `store: false` on every direct Responses inference request. Use the existing deployment resolution, validation and error paths.

| Runvil value | Responses representation and rule |
|---|---|
| System and user messages | Preserve message order and roles in `input`. Do not hoist instructions out of history. |
| Text, image and document inputs | Encode supported text, image and file parts. Reject unsupported sources or part combinations before sending. |
| Assistant message | Keep one message per returned message item, with ordered text, URL citations and refusal blocks. Preserve the item's ID and optional phase privately. |
| Reasoning item | Keep its own assistant message with a reasoning block, even without visible summary text. Preserve the encrypted content and replay fields privately. |
| Function definition | Flatten name, description and parameters. Set `strict: false` to preserve existing optional argument semantics. |
| Function call | Use `call_id` as the Runvil call ID and keep the distinct item `id` privately. Parse arguments as a JSON object. Preserve original argument text when replay requires it. |
| Tool result | Emit `function_call_output` with the matching `call_id`. Test text, error and supported multipart results. |
| Invocation options | Map the resolved output cap to `max_output_tokens`. Apply the reasoning rules below. Send temperature only when supported. |
| Usage | Map input, output, cached input and reasoning counts into existing metrics without adding detail counts twice. |

Preserve the order of standalone reasoning, function call and message items. Support locally constructed assistant history without provider IDs. Reject unsupported output items with a diagnostic naming the item type. Never silently discard a required item or turn a provider operation into a client call.

### Reasoning controls

Use the existing [selection rules](../crates/runvil-types/src/resolution.rs) and the Responses deployment profile. Inspect the resolved thinking mode even when effort is absent. Cover each row with a request fixture or a pre-dispatch error test, including a role that requires thinking off.

| Selection | Wire behavior |
|---|---|
| No preference or role requirement | Omit reasoning controls and leave the model default intact. |
| Disabled on a switchable model | Send `reasoning.effort: "none"` when verified for this deployment. Reject an unrepresentable switch. |
| Disabled on an always-reasoning model | Reject before sending. |
| Disabled on a model that never reasons | Omit reasoning controls. |
| Enabled without explicit effort | Use a verified active default or send the resolved active effort when the switch requires one. Reject if activation cannot be established. |
| Explicit effort | Resolve aliases against the deployment and send the supported literal in `reasoning.effort`. |
| Unsupported manual budget, adaptive mode or unknown explicit capability | Reject before sending. Never silently drop a requested control. |

### Private replay

[translate.rs](../crates-client/runvil-providers/src/translate.rs) currently rejects every message-level replay payload. Extend [replay.rs](../crates-client/runvil-providers/src/replay.rs) to validate the exact Responses formats at their allowed assistant message or block positions. Keep the existing per-payload size limit, reject foreign dialects and malformed fields, and prevent private data from overriding visible content or call identity. Preserve replayable reasoning and message phases across requests. Keep encrypted content out of text previews, Lua views and error messages.

Bind Responses private data to the originating endpoint. At decode time, record the endpoint ID and a stable fingerprint of the effective API root in private replay metadata. Keep credentials and raw URLs out of this metadata. Preserve it through serialization and offline replay, and never include it in provider JSON. Pass the same origin context to buffered and streaming decoders. The current dialect-only helpers lack this context. Add endpoint-aware paths and reject live replay when the origin is missing or cannot be verified.

Before sending, compare every private item's origin with the selected endpoint. Reject a different ID, a changed root under the same ID, a different dialect or mixed origins. Allow a model change on the same verified endpoint. Re-resolve capabilities for the new model and treat reasoning reuse as best effort. Locally authored messages without private data remain portable.

**Pass condition.** A fixture containing reasoning, two calls and an assistant message decodes into ordered output. Append results through `InferenceResponse::exchange`, encode the next request and compare its complete JSON with an independently written fixture. Include distinct item and call IDs, empty reasoning summaries, optional tool parameters and edited history. Reject duplicate call IDs, malformed arguments, misplaced replay data and oversized payloads.

## 4. Connect streaming and direct transport

- Feed the Responses accumulator through the existing bounded SSE framing. Emit provisional text, reasoning summary and argument events. Never emit encrypted data as a delta.
- Use the terminal response object as the authoritative output and pass it through the buffered decoder. Avoid appending final text to previously streamed deltas. Require a valid terminal event before accepting a turn.
- Apply the same termination rules to buffered and streamed output. Validate every call before exposing any pending work.
- In [direct.rs](../crates-client/runvil-client/src/direct.rs), share bearer authentication and model discovery with OpenAI. Send inference to `<base_url>/responses` and consume SSE even without an event callback. Preserve cancellation, pacing and retry behavior.

### Termination rules

| Provider outcome | Runvil result |
|---|---|
| Completed with valid client calls, with or without text | `ToolCalls` and the entire validated batch. |
| Completed with visible text or refusal and no calls | `Stop` with the ordered output. |
| Completed with blank or reasoning-only output and no calls | `EmptyReply` with finish reason `stop`. Preserve the loop's existing exception after an answered tool call. |
| Incomplete due to `max_output_tokens`, with visible text and no calls | `Length` with the partial text and any reasoning items. |
| Same limit before visible text, including encrypted reasoning only | `EmptyReply` with finish reason `length`. Never promote reasoning to the answer or accept this as a normal tool-loop exit. |
| Content filter with no calls | `ContentFilter` for partial visible output, otherwise `Refused`. |
| Incomplete response containing any calls, or a completed response with an unfinished call | Reject the entire batch, including any complete-looking calls. |
| Failed, cancelled, unknown incomplete reason, malformed terminal or premature EOF | Fail the turn and expose no executable calls. |

Preserve reported usage on replies and check available usage events on failures. Do not invent counts when the provider omits them. Test both empty output arrays and nonempty reasoning items with no visible text. See OpenAI's [reasoning and output limits](https://developers.openai.com/api/docs/guides/reasoning/).

### Protect error diagnostics

The [HTTP classifier](../crates-client/runvil-client/src/retry.rs) retains a bounded excerpt of upstream failures. A provider can echo private input even in a short error. For Responses, use the bounded body internally for classification and retry decisions, then expose only safe status, code and diagnostic fields. Apply the same rule to buffered errors, SSE error events and failed terminal objects. Keep explicitly enabled raw debug capture separate from ordinary diagnostics.

**Pass condition.** Verify path, headers and body for both dialects against the local HTTP server. Assert both Responses flags with and without an event callback. Feed equivalent buffered JSON and SSE with fragmented UTF-8, interleaved argument deltas and multiple content parts. Compare ordered output, stop reason, usage and continuation JSON across all three paths. A disconnect after a complete-looking call preview must execute zero tools. Echo a unique private marker in HTTP and SSE failures and assert it is absent from error details, previews and Lua-visible errors. Confirm retry and context-overflow classification still work.

## 5. Verify continuation, compaction and offline replay

Exercise [the scheduler](../crates-engine/runvil-runtime/src/execute/scheduler/chat.rs) and [Lua model loop](../crates-engine/runvil-lua/src/models_loop.rs) with a deterministic two-round run.

1. Return reasoning and two client calls. Execute each once and verify results are matched by call ID even when completion order differs.
2. Inspect the second request for the unchanged prefix, ordered private items and both results. Return final text with citations. Confirm Lua exposes only the intended visible fields and copying a message view preserves private output.
3. Record and replay the run with network access disabled. Compare the reconstructed requests and visible result. Verify that a private replay change breaks prefix equality even when the visible text is identical.
4. Replay the retained private history on the original endpoint with the same model and a different supported model. Verify both requests use the selected model. Then try another Responses endpoint, a changed root under the original ID, mixed origins, missing origin and Chat Completions. Require a pre-dispatch error and zero HTTP requests for each rejected case.

Exercise the termination table through both `models.infer` and `models.loop`. The former offers no tools and must reject calls. For the latter, check reasoning-only replies before and after an answered call. Only a normal empty stop after an answered call may finish the loop successfully. Assert finish reasons, visible text, available usage and tool execution counts.

### Distinguish local replay from provider reasoning reuse

- **Unchanged history.** Append only the new results. Compare the original input, tool definitions, returned items, message phases and encrypted reasoning with the next request. Preserve their order and contents.
- **Edited or compacted history.** In separate tests, edit an earlier message, change the available tools and compact an earlier exchange while retaining a later one. Verify the selected history is sent, each protected exchange stays intact or is removed as a unit, and no tool result is orphaned. Accept a valid continuation even if the provider drops earlier reasoning. Never restore deleted history to force reuse.

OpenAI can [drop reasoning after a prefix change](https://developers.openai.com/api/docs/guides/keep-prefix-unchanged). Runvil guarantees faithful local replay. Provider reasoning reuse after edits or compaction is best effort.

If a fixture demonstrates loss in the shared types or Engine, capture the failing case and make the smallest general correction there. Keep OpenAI wire fields in the adapter.

## 6. Documentation and verification

Update [inference help](../docs/inference.md), the [provider README](../crates-client/runvil-providers/README.md) and [model decisions](../decisions/models-and-conversations.md) with endpoint selection, a side-by-side example, shared credential and root overrides, local history behavior, reasoning reuse limits and unsupported features. Check both facade listings for any exposed dialect changes.

Run focused tests during implementation with `cargo nextest run --locked -p runvil-providers -p runvil-client -p runvil-keys`. Before completion run the full [repository verification checklist](../AGENTS.md#verification), including workspace tests, formatting, Clippy, both rustdoc builds, facade checks, custom lints, structural checks, Deslopfy and wording tests. The acceptance suite must run without credentials.

## Dependent follow-up in runvil-agent

After the Core API is available, update the Agent's Core dependency and make the following changes in the Agent repository.

- In `crates/agent-auth/src/verify.rs`, fetch the built-in OpenAI model list once per discovery pass. Use Core's per-route projection to expose both `openai/<model>` and `openai-responses/<model>` from one credential. Build each selector from its endpoint ID. Keep unrelated custom entries separate even when their URLs match.
- In `crates/runvil-agent/src/auth_cmd.rs`, accept `--dialect openai-responses` for custom endpoints. Update CLI help, invalid-value diagnostics and saved endpoint round-trip coverage.

**Agent pass condition.** A local server sees one model-list request for the built-in credential. Both selectors appear and route inference to their respective paths. A custom Responses endpoint survives CLI save and reload, uses its own key and sends to `/responses`. Existing CLI defaults still select Chat Completions.

## Protocol references

Use OpenAI's [migration guide](https://developers.openai.com/api/docs/guides/migrate-to-responses/) for wire differences, [conversation state guide](https://developers.openai.com/api/docs/guides/conversation-state/) for stateless replay, [function calling guide](https://developers.openai.com/api/docs/guides/function-calling/) for schema defaults and call IDs, and [streaming guide](https://developers.openai.com/api/docs/guides/streaming-responses/) for event fixtures.
