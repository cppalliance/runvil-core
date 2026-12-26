# Runvil client API review

Runvil's client crates are Rust libraries for applications that use AI models. Suppose you're adding a model picker to one of those applications. A user saves the address of a local server, clicks **Refresh models**, picks a model and asks it a question. The application should be able to show the answer as it arrives, report how many tokens it used and remember the user's choice for the next run.

Asking the question is the easiest part. Runvil gives you one operation, `infer`, whether your application talks to a single model or lets the user choose among dozens. The client formats the request and checks the reply.

I'd fix two problems first. I reproduced both through the public API:

- **The same answer can pass or fail validation depending on when the bytes arrive.** I sent Runvil a deliberately malformed reply twice. It reported an error the first time and returned “ok” the second time. [How the reader misses the last message](#reading-a-model-reply).
- **Two successful saves can leave the user with only one of their changes.** I saved two different model preferences at the same time. Both calls reported success. When I read the preferences back, only one remained. [How one edit overwrites another](#saving-settings).

Both fixes belong inside the libraries. An application can't check bytes the client stopped reading, and every application that shares a settings store would otherwise need to coordinate its own writes. Confidence: high, both examples failed under controlled conditions.

The largest API improvement would be to let the model picker use information Runvil already has. Today the application has to guess whether the user configured a server, supply a made-up model name to list real models, then turn a model ID into a string that Runvil parses back into an ID. [Following a selection from the settings screen to the first request](#building-a-model-picker) shows where those extra steps go wrong.

## Which crate does what?

- [runvil-keys](runvil-keys/src/lib.rs) reads saved settings and environment variables. It tells the application which servers and credentials are available.
- [runvil-providers](runvil-providers/src/lib.rs) knows how different services, such as OpenAI and Gemini, represent requests and replies. It translates data without making network calls.
- [runvil-client](runvil-client/src/lib.rs) makes the network calls. It lists models, sends prompts, reads replies and also offers Brave web search.
- [harness-client](harness-client/src/lib.rs) connects those services to the Harness, the part of Runvil that runs a prompt and coordinates model calls, tools and recording. Runvil calls the application that uses the Harness a **Host**.

The review follows the tasks below. Code marked **Proposed** illustrates changes to the current API.

- [Reading a model reply](#reading-a-model-reply): when the application can display text, trust a result or run a tool.
- [Saving settings](#saving-settings): concurrent edits, failed saves, recovery and selecting the right account.
- [Building a model picker](#building-a-model-picker): which servers to ask, how to list models and how to use the exact choice later.
- [Sending a request](#sending-a-request): output limits, initialization, rejected keys, timeouts and retries.
- [Running and resuming a prompt](#running-and-resuming-a-prompt): model preferences, shared clients, recording and replay.
- [Offering web search](#offering-web-search): configuration, argument errors, missing results and request limits.
- [Writing a provider adapter](#writing-a-provider-adapter): translating messages, preserving tool history and reading provider data directly.
- [How I checked the review](#how-i-checked-the-review): tests, independent first impressions and limits of the evidence.

## Reading a model reply

An **endpoint** tells Runvil where to send a request. It includes the server address, the protocol the server speaks and an optional API key. Here's the simplest version of the application: ask a question, wait for the complete answer and return just its text.

```rust
use runvil_client::{DirectClient, Endpoint};
use runvil_types::{Error, InferenceBroker, InferenceRequest};

async fn ask(endpoint: Endpoint, name: &str) -> Result<String, Error> {
    let client = DirectClient::from_endpoint(endpoint, name)?;
    let request = InferenceRequest::prompt(client.model_id().clone(), "What changed?");
    let reply = client.infer(request, None).await?;
    Ok(reply.visible_text())
}
```

`None` means “don't call me with progress updates.” The client still reads the answer as the server generates it. An application that wants to display text as it arrives passes a callback instead. The [chat example](runvil-client/examples/chat.rs#L18) uses one to print progress dots.

That distinction matters when the model asks the application to do something, such as write a file. The application might receive the file name and some of the contents before the connection fails. It can show progress immediately, but it should wait until `infer` succeeds before deciding whether to write the file.

Runvil already makes this distinction well. A successful reply lists the tool calls awaiting the application's approval in `pending_calls()`. After the application supplies a result for each call, `reply.exchange(results)?` gives it the messages to append to the conversation. Saving just `visible_text()` would lose the tool calls and any extra data the provider requires on the next request. See [the complete example](../docs/inference.md#continue-a-tool-turn).

### Runvil can stop reading before it checks the whole reply

I tested `DirectClient::infer` with a local server that sent replies in Gemini's format. The first reply contained two messages:

1. The answer is “ok”. The model has finished generating text.
2. The prompt used 2 tokens and the answer used 4, for a total of 6. A token is a unit the provider uses to measure the amount of input and output.

When the client received both messages in its first read, `reply.usage()` reported 6 tokens. When the first read contained only the answer, Runvil returned “ok” without ever reading the token count. An application displaying the cost of that answer would have the text but lack the figures needed to calculate it.

I then changed the second message. Instead of reporting token counts, it announced the end of the answer a second time. When Runvil received both messages together, it caught the duplicate ending and returned `MalformedResponse`. When the first read contained only the answer, Runvil returned success. It never checked the second message.

### What was split, exactly?

There are three different ways to divide up the same reply:

- **Messages in the reply.** Gemini uses Server-Sent Events (SSE) for this type of response. Each event is a message in the response body. In the examples, a blank line separates the answer from the next message.
- **HTTP transfer chunks.** An HTTP/1.1 server can send the response body in length-prefixed pieces using `Transfer-Encoding: chunked`. My first test server did that. I varied whether one transfer chunk contained both events or each event had its own chunk.
- **Bytes returned to Rust.** Runvil asks the HTTP library, `reqwest`, for more bytes by calling `response.chunk().await`. Each call can return part of an event, one event or several. The method name doesn't establish how the server encoded the response.

I repeated both tests using `Content-Length` instead of chunked transfer encoding. For the token-count test, I made two requests. The server returned the same 177-byte body each time.

For the first request the server wrote the whole reply at once. For the second it waited for Runvil's first progress callback before writing the token count. That made sure Runvil had already read the answer. The server finished writing before the callback returned, so the client could have read the rest.

The token count disappeared again. The duplicate-ending test used a 132-byte body and again changed from failure to success.

These tests establish that the bug can occur with either way of sending an HTTP/1.1 body. They used synthetic replies. They tell us how Runvil behaves, not which transfer encoding Gemini uses in production or how often Gemini sends a separate token count.

### Why the reader misses the second message

The public decoder offers `push(bytes)`, `finished()` and `finish()`. A natural reading is that once `finished()` returns true, the caller can stop supplying bytes and call `finish()` to get the answer. That's what [Runvil's own HTTP reader](runvil-client/src/direct.rs#L617) does.

The problem is that `finished()` becomes true when the model says it has stopped generating. [The decoder](runvil-providers/src/translate.rs#L278) processes every complete message already handed to it. If checking the next message would require another read, the client never asks for it. `finish()` can check only the bytes it received. [The Gemini decoder](runvil-providers/src/gemini_reply.rs#L72) accepts a separate token count but rejects a second message saying the answer has ended. That explains both results.

**Proposed fix:** for Gemini, read to the end of the HTTP response body. Then ask the decoder to check that the model actually finished. The end of this response body is enough; the underlying connection can stay open for another request.

```rust
while let Some(bytes) = next_chunk().await? {
    for event in decoder.push(&bytes)? {
        preview(event);
    }
}
let reply = decoder.finish()?;
```

Keep the size limit and the timeout on each read. A server that leaves the body open after the answer could now make the caller wait until the timeout. If a protocol guarantees that a particular message ends the entire reply, its decoder can stop at that message even when more bytes arrived with it. The protocol must determine which messages count.

The loop change is small. The decision about when to stop needs a separate check for each protocol. For example, [OpenAI Responses rejects messages after its final answer](runvil-providers/src/responses_reply.rs#L236). I traced that code but only ran the HTTP experiment with Gemini.

**Regression test:** give [the existing reader tests](runvil-client/src/direct-tests.rs#L793) both complete examples, splitting the body at every possible byte position. The first must always report 6 tokens and the second must always fail, with or without progress updates. Separately test an interrupted reply and a server that never ends its response. Verify the client sends each accepted request only once. Confidence: high on the bug, medium on reading to the end for every provider because their completion rules differ.

## Saving settings

Runvil lets a prompt ask for a model by **role**. For example, the user might choose a small model for quick tasks and a larger model for difficult questions. The prompt can then ask for Fast or Strong without knowing which models that user picked.

The application saves those choices through `KeyStore`. A simple settings screen can use:

```rust
let store = KeyStore::open_default();
store.set_role("fast", Some("gemini/gemini-2.5-flash"))?;
store.set_role("strong", Some("gemini/gemini-2.5-pro"))?;
let saved = store.roles()?;
```

The names for opening a store make a useful distinction. `open_default` normally uses the operating system's credential store with an encrypted file as a fallback. `open_vault_only` chooses a directory for those files, as does the `CREDENTIALS_DIR_ENV` override. `in_memory` gives a test a fresh store whose contents disappear when its last copy is dropped. `with_backend` lets a test or application supply its own storage.

### Saving Strong can undo a successful save of Fast

The sequential calls above work. Now suppose the application saves each preference as the user changes it. The first save might still be running when the second starts.

I gave two threads copies of the same `KeyStore`. I used the public `KeyBackend` interface to make both threads read the old preferences before either could write. Here's how the edit plays out if Fast saves first:

1. The first thread reads the saved preferences. The list is empty.
2. The second thread reads the same empty list.
3. The first thread adds Fast to its copy and saves the whole list.
4. The second thread adds Strong to its copy and saves the whole list.

Both `set_role` calls reported success. Only the last writer's choice survived. Whichever thread writes last can erase the other's change.

The API invites callers to think they're updating one preference. In fact, [`set_role`](runvil-keys/src/store.rs#L440) reads and replaces [a single record](runvil-keys/src/store.rs#L767) containing all roles, server addresses and custom server definitions. Even if each replacement is atomic, the second writer can still start from an old copy. The same risk applies when two users of that record edit different kinds of settings.

**Fix:** give [copies of one store](runvil-keys/src/store.rs#L208) a shared lock covering the entire read, change and save. Use the same internal operation for edits and resets. The public calls can stay as they are. This makes simultaneous writes wait their turn. It protects copies of one store; two processes opening the same files would need coordination in the storage layer.

For a regression test, pause the first edit after its read, start a second edit, then let the first finish. Check that both choices survive. Repeat with a server address and a role, and verify that a failed save lets the next save proceed. Confidence: high, I could reproduce the lost edit on demand. I didn't measure how frequently saves overlap in either application.

### When a save fails, what should the settings screen say?

A user adds a server called Lab. They enter its address and API key in one form and click **Save**. If the application reports an error, do they need to enter the whole form again, or just the key?

[`upsert_custom_endpoint`](runvil-keys/src/store.rs#L366) validates both inputs, saves the server definition, then saves the key separately. If the last operation fails before writing anything, Lab already exists. The application can ask for just the key and call `set`.

There's another failure that needs different advice. Runvil can keep a value in the operating system's credential store or in its encrypted fallback file. [When it writes a new value](runvil-keys/src/store.rs#L796), it also removes the older copy from the other location. If that removal fails, the save reports an error even though one copy changed. Reads prefer the operating system's copy, which could be the old value or the new one.

This also affects [removing a custom server](runvil-keys/src/store.rs#L317). Runvil deletes its key first. If saving the revised list of servers fails before the write, [retrying by name works](runvil-keys/tests/it/main.rs#L419). If the revised list was saved and removing the fallback copy failed, that name may already be gone. I traced this second case in the code. It still needs a test that forces cleanup to fail.

**Proposed:** put what actually succeeded in the existing `runvil_types::Error`. Let the application distinguish a known partial save from a result it needs to check again. For example:

```rust
match store.upsert_custom_endpoint(id, name, url, dialect, Some(key)) {
    Ok(saved) => show_saved(saved),
    Err(e) if e.definition_saved_key_pending() => offer_key_retry(id, e),
    Err(e) if e.write_outcome_uncertain() => reload_settings_and_explain(e),
    Err(e) => show_edit_error(e),
}
```

This requires `KeyBackend` to say what callers may assume when `set_bytes` or `remove` fails. An implementation that can't tell whether a write took effect should be able to say so. Test failures before and after each write and while removing each old copy. Compare the advice offered with what `get_bytes` can read afterward. Confidence: high, these outcomes require different actions.

Two changes would also make the console's messages more accurate:

- **Say where the save went.** `storage_kind()` names the primary store. `set` returns the `StorageKind` that actually accepted the key. A custom server save returns the server entry instead, so [Agent reports the primary store](../../runvil-agent/crates/agent-auth/src/server.rs#L545) even when [settings went to the fallback](runvil-keys/src/store.rs#L1253). Return the actual destinations of the settings and key separately. A vault's `label()` should also work when the user chose a different directory. Test a save where the two values go to different places. Confidence: high, the console currently has to guess.
- **Don't advise a reset for an edit that was too large.** [Saving new settings](runvil-keys/src/codec.rs#L29) and [reading existing ones](runvil-keys/src/codec.rs#L110) both advise clearing settings above 256 KiB. A rejected edit [leaves the old settings intact](runvil-keys/src/store.rs#L1021). In that case tell the user to reduce the edit. Offer a confirmed reset only when existing settings need recovery. Test each message against its respective failure. Confidence: high, resetting after a rejected edit would discard unrelated working preferences.

These changes affect console messages and error handling. They let applications give useful recovery advice without requiring two independent storage systems to commit a change together.

### Removing a saved account by name can select a different one

Consider a custom server saved as `google` before Runvil recognized that word as another name for Gemini. [Core has tests for this situation](runvil-keys/src/store.rs#L1108). Current checks prevent creating a new entry with the same conflict.

The settings screen can still find the custom server using its unique key variable. The trouble begins if it then calls `remove(&entry.id)`. That starts a fresh lookup of `google`, and [built-in names take priority](runvil-keys/src/store.rs#L284). The application can remove the Gemini key when the user meant the custom server.

[Agent's removal command](../../runvil-agent/crates/runvil-agent/src/auth_cmd.rs#L256) and [its command for testing every account](../../runvil-agent/crates/runvil-agent/src/auth_cmd.rs#L331) look entries up a second time by ID. [Agent's model picker](../../runvil-agent/crates/agent-auth/src/verify.rs#L151) already uses the safer approach. The immediate change for removal is one argument:

```rust
let (entry, is_custom) = store.lookup_provider(query)?;
let status = store.status_for(&entry, is_custom)?;
// After the user confirms the selected account:
let removed = store.remove(&entry.key_env)?;
```

**Proposed longer-term API:** return a selection that remembers which store entry produced it. That also eliminates the separate `is_custom` flag the caller must pass back for status.

```rust
let account = store.provider(query)?;
let status = account.status()?;
let removed = account.remove()?;
```

Before removal, check that the selection still refers to the same entry. Extending the existing collision tests to cover a changed or deleted selection would guard against removing a replacement. Confidence: high on fixing the second lookup, medium on adding a selection type because it introduces a new lifetime for callers to manage.

### What a reset leaves behind

`remove` on a built-in provider deletes the saved key and keeps its address. On a custom server, it also removes the definition. `set_base_url` with a blank address restores a built-in provider's default but leaves a custom server's address unchanged. Supplying a blank key when updating a custom server keeps the saved key.

`reset_settings()` is different again. It removes roles, custom definitions and address overrides but keeps the keys. If a restored default or a recreated server points somewhere different, the Host must get approval before sending a retained key there.

The Hub download API shows how the library can help. [`AssetEndpoint`](runvil-keys/src/assets.rs#L60) pairs the effective Hugging Face address with the optional token approved for that address and its source. A public download can proceed anonymously. If the user changes the address, `CredentialStatus::saved_for_other_url` lets the console explain why a saved token is unavailable there. [The tests cover reopening the vault and resetting settings](runvil-keys/tests/it/main.rs#L221).

## Building a model picker

Runvil Agent and Runvil Workshop both let a user choose a model. To fill in that menu, each application needs to answer three questions: which servers did the user configure, which models does each server offer, and how do I ask for the exact model the user chose?

### Which servers should Refresh contact?

Runvil already knows the default address for Unsloth, a server a user can run on their own machine. Knowing the address doesn't mean the user installed Unsloth. Runvil therefore treats the act of saving a local address as an instruction to include that server, even if the user accepts the suggested address without changing it.

I started with an empty store and an empty environment. I saved the suggested address and compared two ways of reading the settings:

- `endpoints_with_env` listed zero configured servers before the save and one afterward. That's what a model picker needs.
- `resolve_for_run_with_env` returned identical lists of endpoints before and after the save. It always includes potential destinations so it can explain, for instance, that the model a user requested requires a missing key.

Why don't both applications just call `endpoints()`? One bad server address causes that whole operation to fail. The applications want to show the other servers' models and report the bad address separately.

[Workshop](../../runvil-workshop/crates/workshop/server/src/direct.rs#L207) tries to infer whether the user saved an address by comparing it with the default. [Agent](../../runvil-agent/crates/agent-auth/src/verify.rs#L196) checks the environment as well. Both can skip the user's saved Unsloth server because its address still matches the suggestion.

**Proposed:** [the settings reader already knows](runvil-keys/src/store.rs#L699) which local addresses the user supplied. Keep that information with each endpoint in the result of `resolve_for_run`. Let the application ask for just the configured ones without reading settings a second time:

```rust
let run = store.resolve_for_run_with_env(true, read_env)?;
for endpoint in run.configured_endpoints() {
    schedule_listing(endpoint);
}
```

The application still decides whether to contact a server. It can show the errors for other providers alongside the working models. The change replaces two different guesses in Agent and Workshop. Extend [the saved-default test](runvil-keys/tests/it/main.rs#L336) to cover an untouched suggestion, a saved identical address, an environment override and a cleared setting, each alongside an unrelated invalid address. Confidence: high, the distinction disappeared in the public API test.

### Why do I need to pick a model before I can list the models?

`DirectClient` represents a connection to one particular model. It's also the object that offers `fetch_models()`. To create one before the menu exists, [Agent supplies the model name “probe”](../../runvil-agent/crates/agent-auth/src/verify.rs#L124) and [Workshop supplies “discovery”](../../runvil-workshop/crates/workshop/server/src/direct.rs#L219).

The server needs its address and credentials to answer a listing request. The invented name is used only to satisfy the client constructor.

**Proposed:** let `BrokerPool`, which already shares HTTP connections across models, list models for an endpoint. The `limits` below specify how long to wait for data and how much to read.

```rust
let models = pool.fetch_route_models(&endpoint, limits).await?;
```

There's a useful difference between the two existing listing methods. `fetch_models` lists models for one way of talking to the server. `fetch_route_models` also includes other supported ways to use those models, such as OpenAI's Responses API. A single call to OpenAI can supply both sets of choices. Workshop currently [filters out one route by name](../../runvil-workshop/crates/workshop/server/src/direct.rs#L219) to avoid fetching that list twice.

Moving listing to the pool would change both applications. It would let them share HTTP connections without assuming providers apply the same rate limits to listing models and generating answers. A test should see one HTTP request for both OpenAI choices and verify that refreshing the menu leaves existing conversations alone. Confidence: high, both applications have invented their own placeholder.

### How do I know I got the whole list?

Some servers return a page of models and a value to send back to request the next page. If the same value comes back again, the client may be reading the same page repeatedly.

My local server returned one Gemini model and the same `nextPageToken` twice. Runvil reported success with two copies of the model. [The listing loop](runvil-client/src/direct.rs#L290) appends the page before it checks whether the token changed. It also stops after 32 pages and returns success even if the server says there are more. [The Anthropic reader](runvil-client/src/direct.rs#L950) can stop early if the server says there are more models but leaves out the ID needed to request them.

**Fix the loop before changing the API.** Report an incomplete listing for that provider when a token repeats, the server omits a required token, or another page is still outstanding at the limit. Otherwise the application can tell a user their usual model disappeared when the listing actually failed. Test a repeating token, a cycle of two tokens and two 32-page responses, one complete and one with another page pending. Confidence: high, a repeated page produced a successful duplicate list.

### Can I use the model the user clicked without parsing its name again?

Runvil represents the user's choice with a `ModelId`. For `lab/team/model`, `lab` is the name the application gives the server, and `team/model` is the name the server expects. The slash inside the model name is significant.

The server may also report what the model supports. Runvil puts those details in a `ModelDescriptor`. For instance, the descriptor can say how much conversation fits in a request. Two installations of the same model can have different limits.

[Workshop](../../runvil-workshop/crates/workshop/server/src/direct.rs#L140) already has the descriptor when the user clicks. To configure a `Broker`, the client that routes requests among several models, Workshop turns the ID into text, selects that text twice and separately supplies the descriptor.

This matters even for something as small as a space. I supplied `" team/model "` as the model name. A direct client kept both spaces, as [the model ID contract](../crates/runvil-types/src/model/catalog.rs#L18) promises. The broker parsed `"unsloth/ team/model "` as `"team/model"`. The [code that reads typed input](runvil-client/src/broker.rs#L182) trims whitespace. [The broker then looks up the descriptor by the changed ID](runvil-client/src/broker.rs#L292). That can lose the user's selected model and its limits together.

**Proposed:** accept the exact ID for programmatic selections. Keep the forgiving text parser for a name somebody typed.

```rust
let id = info.id().clone();
let config = config
    .with_model_id(id.clone())
    .with_role_id(ModelRole::Default, id)
    .with_model_info(info);
```

The second selection is intentional: Workshop wants the menu choice to override a previously saved Default role. [The Harness section](#running-and-resuming-a-prompt) explains why changing just the first choice would leave that role in control.

This adds two methods but reuses the broker's existing checks. Test two distinct models whose names differ only in surrounding spaces. Check the exact model sent to the server and the limits used for each. Confidence: high on the mismatch, medium on its frequency in real model names.

### Why does a name returned by OpenAI discovery fail in the short constructor?

OpenAI offers two APIs for generating an answer: Chat Completions and Responses. Both can use the same server address and API key, but the request formats and supported features differ. A **route** is a named way to reach a model. Runvil [offers both routes](runvil-client/src/direct-tests.rs#L473) as separate menu choices.

I tried to use one of those choices directly:

```rust
let client = DirectClient::from_slug("openai-responses/gpt-5.4-mini", key)?;
```

That fails today. `from_slug` expects a name in [the built-in provider list](runvil-providers/src/catalog.rs#L169). OpenAI is a provider. `openai-responses` is a second route for that provider. Today the reliable way to switch is to call [`responses_sibling()`](runvil-providers/src/endpoint.rs#L69) on the configured OpenAI endpoint, then pass the resulting endpoint to `DirectClient::from_endpoint`. This also preserves any address override.

The distinction shows up in errors too. When I supplied a malformed OpenAI address, `invalid_endpoint_urls` listed only `openai`. [Agent checks the name the user selected](../../runvil-agent/crates/agent-host/src/runner/broker.rs#L397), so choosing Responses can yield “unknown endpoint” instead of explaining which address to correct.

**Proposal:** define once which routes belong to the built-in OpenAI entry. Use that rule when listing affected addresses and when constructing a client from a built-in route name. Keep a single key in the settings screen. Test that both routes share an overridden address, use their own request formats and report a bad address consistently. Confidence: high on correcting the diagnostic, medium on broadening `from_slug` because the explicit endpoint path works today.

### Will the same choice still work when the user resumes a run?

RunPod adds another piece of information: which running installation of a model to contact. At RunPod's standard address, `runpod/a/team/m` means installation `a`, model `team/m`. When the user supplies the installation's address directly, `a/team/m` is the complete model name.

[Runvil parses this distinction](runvil-client/src/broker.rs#L148) but returns only the endpoint and model ID. To save a run, [Agent works backward](../../runvil-agent/crates/agent-host/src/runner/metadata.rs#L60) from the difference between the typed text and the model name to infer the installation. [On resume it compares a rebuilt name with the input](../../runvil-agent/crates/agent-host/src/runner/metadata.rs#L187).

Reading the two implementations suggests a specific failure: `runpod/a / team/m` can work on the first run but fail on resume when entered exactly the same way. The first parser trims spaces around the second slash. The comparison on resume expects `a/team/m`. I didn't run the application to reproduce this case.

**Proposed:** have `resolve_model` return a named result with the installation, model ID, endpoint and original spelling. Give the same parser responsibility for checking a saved choice. Keep the application responsible for what it records about a private server address.

```rust
let route = config.resolve_model(input)?;
record_target(route.model_id(), route.deployment(), route.endpoint())?;
```

This changes callers that unpack the current tuple. A smaller fix is to reject spaces around the installation separator consistently. Test both forms of RunPod address, names containing slashes, equivalent spellings and a genuinely changed installation. Keep [the existing rejection of ambiguous destinations](runvil-client/src/broker-tests.rs#L259). Confidence: high that the parsing is duplicated, medium on the replacement API.

## Sending a request

Once the user picks a model, the application has enough information to send a question. Three details matter to the user: how long the answer can be, whether the service accepted the request and what to do if the call fails.

### Does setting an output limit actually limit this answer?

Imagine the user selected a model that can generate up to 8,192 tokens. Your application wants a short summary of at most 512 tokens. Those are two separate choices in Runvil:

```rust
let client = client.with_max_output(model_limit);
let request = request.with_options(options.with_max_tokens(summary_limit));
```

`with_max_output` tells Runvil what the model can handle. Runvil can reject a request that exceeds that number before sending it. `with_max_tokens` tells the provider how much to generate for this particular answer.

I checked the outgoing request for a local Chat Completions model. Setting only `with_max_output` left the `max_tokens` field out of the request. [Chat Completions](runvil-providers/src/openai.rs#L76) lets the provider pick a default in that case. [Anthropic](runvil-providers/src/translate-tests-reasoning.rs#L74) requires a number, so Runvil supplies one and lowers it if necessary to fit the model. An application that promises a specific limit needs to set it on the request.

The distinction makes sense. The documentation for both `DirectClient` and `BrokerConfig` should show these two calls together. Confidence: high, the outgoing request confirmed the difference.

### Raising a limit can take effect later than expected

I tried changing the output limit on a local model that had no known maximum. I saved the original description of the model, set the limit to 128, then changed it to 512.

```rust
let original = client.model_info().clone();
let client = client.with_max_output(small).with_max_output(large);
let before = client.model_info().max_output();
let client = client.with_model_info(original)?;
let after = client.model_info().max_output();
```

`before` was 128. `after` was 512. Giving the client the same model description it started with changed the limit.

[The direct client](runvil-client/src/direct.rs#L225) remembers the latest setting, 512, but compares it with the model description it already reduced to 128. Restoring the original description removes that earlier reduction. [The broker](runvil-client/src/broker.rs#L85) applies only the last setting to the original description. The same difference applies to `with_context_window`, which controls how much conversation the model can handle at once.

**Fix:** keep the original model description and calculate the effective limits from that description and the latest settings. The direct client will need to retain some additional information. Test lowering and raising both limits, then supplying the original description again. Both clients should report 512 throughout the last two steps unless the model itself has a lower maximum. Confidence: high, the direct client reported both numbers in the test.

### What happens if the HTTP client can't start?

Application code already looks ready to report a setup failure:

```rust
let broker = Broker::new(config)?;
let search = WebSearchClient::try_new()?;
```

The search call reports a normal error if HTTP setup fails. The model call can panic instead. [Direct client construction](runvil-client/src/direct.rs#L186) and [the first broker in a pool](runvil-client/src/pool.rs#L87) use `reqwest::Client::new`. [That constructor documents a panic](https://docs.rs/reqwest/0.13.4/reqwest/struct.Client.html#method.new) if it can't initialize secure connections or name resolution. The caller's `?` only handles returned errors.

Search has another surprise. If initialization fails, [`WebSearchClient::new` and `Default`](runvil-client/src/search.rs#L375) try again with the system proxy disabled. If that also fails, the caller finds out on the first search. [The Web Plugin uses `try_new`](../../runvil-plugin-web/crates/plugin-web/src/web.rs#L144) to learn about the problem immediately.

**Fix:** use the fallible HTTP constructor for models too. Store a shared client only after initialization succeeds. Let the application explicitly choose whether to use a proxy. Test a failed initialization followed by a successful retry in the same pool, checking that the proxy setting stays the same. Confidence: high on the documented panic path, medium on changing search constructors because some applications may prefer to defer setup errors. I didn't induce an operating system failure.

### Why does Agent have to read the English error message?

When a user enters an API key, Agent tries to list models. It needs to distinguish “the service rejected this request” from “we couldn't reach the service.” The first gives the user a reason to check their key or permissions. The second suggests a connection problem.

My test server returned HTTP 403, meaning it refused the request. I used the same Gemini client for two calls:

- Asking a question with `infer()` returned `Unavailable` with two extra fields identifying the reason, `provider_rejected_key`, and the key setting, `GEMINI_API_KEY`.
- Listing models with `fetch_models()` returned `Unavailable` with neither field.

[Agent searches the message](../../runvil-agent/crates/agent-auth/src/verify.rs#L272) for “did not accept the credentials” and “status 403”. Editing the English could change the application's behavior. [The listing code](runvil-client/src/direct.rs#L355) also waits to read the error message from the server. If the message stalls, a refusal that Runvil has already received can appear to be a timeout. [The question path](runvil-client/src/direct.rs#L494) can report the refusal immediately.

**Proposed:** use the same handling for HTTP 401 and 403 in both operations. Include the numeric HTTP status on the shared error so callers can write:

```rust
if let Some(status) = error.provider_rejection_status() {
    return show_rejection(provider, status);
}
```

Keep the original model selection in [broker errors](runvil-client/src/broker.rs#L440) so the user knows which setting to correct. This change affects Agent and how recorded errors are saved and restored. Extend [the rejection tests](runvil-client/src/direct-tests.rs#L559) with different wording, a slow error body and a recorded error read back from the journal. Confidence: high, I reproduced the difference and found the caller parsing the message.

### Is it safe to retry after a timeout?

`Timeout` alone can't answer that question. The client might have been [waiting for the server to respond](runvil-client/src/direct.rs#L489), [reading an explanation of a refusal](runvil-client/src/direct.rs#L518) or [partway through a successful answer](runvil-client/src/direct.rs#L571). Even a timeout before the first response leaves open the possibility that the server processed the request.

Runvil already makes a useful choice here. It [retries certain temporary refusals](runvil-client/src/retry.rs#L61) up to three times. Once it receives a successful HTTP status, it reads the answer outside that retry loop. An interrupted answer won't automatically cause a second submission, even when the application didn't ask for progress updates.

`with_request_limits` sets a timeout for each receive and a maximum response size. A request that keeps making progress can take much longer than that timeout. An application promising an overall deadline needs to bound the entire call, including waiting for earlier requests and retry delays.

**Proposed:** for applications that offer a Retry button, expose what the client actually saw, for example `error.inference_phase()`. “The answer was interrupted” is more useful than “timed out.” Avoid promising that another submission is safe. Test all three kinds of timeout, how many requests reached the server and whether [a requested waiting period survives the timeout](runvil-client/src/pool-tests.rs#L275). Confidence: medium, the extra information helps interactive applications but simpler callers can just report the failure.

## Running and resuming a prompt

A prompt can ask several models questions and use tools between questions. The Harness coordinates those steps. A **broker** is the object it asks to choose among configured models and send each request. A single `DirectClient` and a multi-model `Broker` both implement `InferenceBroker`, so the Harness can use either one.

For example, here the application supplies a recorder to save what happens, a timer for waits, and two choices of model:

```rust
use harness_client::{Broker, BrokerConfig, TokioTimer};
use runvil::{Harness, RunSetup};
use runvil_types::ModelRole;
use std::sync::Arc;

let config = BrokerConfig::new(endpoints)
    .with_model("gemini/gemini-2.5-pro")
    .with_role(ModelRole::Fast, "gemini/gemini-2.5-flash");
let broker = Arc::new(Broker::new(config)?);
let setup = RunSetup::new(recorder, broker.clone(), Arc::new(TokioTimer));
let report = Harness::new(host, prompt, setup).run().await?;
let text = report.result?;
```

The last two lines answer separate questions. Was the Harness able to run and record the execution? If so, how did the prompt end? A model failure can appear in `report.result` after a tool already wrote a file. Starting the prompt over could repeat that work.

### Why is the prompt still using the old model?

In the example, Pro handles ordinary requests and Flash handles Fast requests. Now suppose the user has also saved an explicit choice for the Default role. Calling `setup.selected_model(id)` preserves every role, including Default. The [Harness chooses that explicit Default first](harness-client/tests/broker.rs#L158), then the selected model, then the first entry in the broker's list.

When the application creates `RunSetup`, it inherits the broker's choices. To change just Default on a setup that already contains Fast and Strong, the application can edit that one entry:

```rust
setup.role_models.insert(ModelRole::Default, id);
```

The similarly named `role_models(...)` method [replaces the whole map](../crates-harness/harness-runner/src/harness.rs#L243). Showing the one-line edit beside that method would save callers from accidentally throwing away the other preferences. Confidence: high, the [public map](../crates-harness/harness-runner/src/harness.rs#L111) already supports this operation.

Saved preferences have a separate issue. `set_role` accepts `" Fast "` and saves it as `"fast"`. I supplied both spellings with different models to [`replace_roles`](runvil-keys/src/store.rs#L455). It accepted both and kept the entry it encountered last. [Agent's lookup](../../runvil-agent/crates/runvil-agent/src/auth_cmd.rs#L599) lowercases the input but leaves the spaces, so the spelling used to save a preference can appear to have no saved value.

**Proposed:** use [the same spelling rules](runvil-keys/src/endpoints.rs#L157) when saving and reading, and reject conflicting entries before replacing the user's preferences. Let a caller use `store.role(input)?` for a single lookup. Test all names in `VALID_ROLES`, mixed case, spaces, clearing a choice and preserving the previous map after a conflict. Confidence: high, the conflicting inputs were accepted in the test.

### What changes when the user replaces a key during a run?

An application can prepare a new broker for future runs while the current run keeps using the one it started with. `broker.reconfigured(config)?` does this for a single replacement. If the application also supports temporary overrides, it can create one `BrokerPool` at startup and share connections and waiting periods across brokers:

```rust
let next = pool.prepare(config, current.as_ref())?;
```

The application decides when to make `next` the default. [Agent](../../runvil-agent/crates/agent-host/src/runner/broker.rs#L202) checks web search before making a replacement available. [Workshop](../../runvil-workshop/crates/workshop/server/src/direct.rs#L103) can clear the picker after a failed refresh. Those are good reasons to let the application make the decision. A failed refresh shouldn't quietly give a new run the old credentials.

One small inconsistency: I replaced the omitted request limits with [their exact defaults](runvil-client/src/transport.rs#L14), 120 seconds and 16 MiB. `prepare` created another broker even though it promises to reuse the current one when the effective settings match. [The comparison](runvil-client/src/broker.rs#L343) checks whether the values were supplied. Compare the values after filling in defaults and extend [the reuse test](runvil-client/src/broker-tests.rs#L37). Confidence: high, I checked object identity. Priority is low because the HTTP connections are still shared.

### What does resuming restore?

The journal records the choices and answers from a run. When a user resumes, the Harness can replay previously recorded answers instead of contacting a model again. The important question is whether the journal saved the list of models and their capabilities. It can save that list before it records the first step.

`session.recorded_models()?` answers that question directly. If the journal contains the list, replay can start without connecting to a model provider. The application uses `session.setup_deferred`, and the Harness calls `LiveServices::resolve_broker` with the saved model ID when it needs a new answer.

If the journal lacks the list, the application needs to supply a ready broker at startup so the Harness can obtain it. [The replay test](harness-client/tests/signed_turn.rs#L262) demonstrates replaying one answer before going online for the next.

### Turning off progress updates doesn't turn off recording

In my local Gemini tests, every successful call to `infer(request, None)` still had a value in `reply.raw()`. Besides the normal answer, [the native reader](runvil-client/src/direct.rs#L625) keeps the outgoing request and the original stream of messages. [Chat Completions](runvil-client/src/wire/stream.rs#L801) keeps the request and a reconstructed response.

Those copies are useful for diagnosing a provider problem. They also take memory and can repeat much of a conversation in the journal. [The runtime's debug setting](../crates-engine/runvil-runtime/src/execute/scheduler/chat-tests.rs#L329) controls whether the application receives a debug event. [The journal](../crates/runvil-journal/src/answer.rs#L13) separately saves the extra copy whenever the client supplied one.

**Proposed:** give `DirectClient` and `BrokerConfig` an explicit choice about retaining the extra bodies. For example, `client.clone().with_raw_capture(true)` could enable it for a diagnostic session. Keep all validated messages and data required to continue the conversation in either mode. A caller can clear `reply.raw` today, but by then the client has already built the copy.

This requires changes to both readers and to broker reuse. Verify that the same recorded tool conversation can resume in both modes, with the extra bodies present only when selected. Confidence: high on the observed retention, medium on making it opt-in because some diagnostic tools may already rely on it.

### Two details for the Harness examples

`RunSetup::streaming` supplies text and reasoning as they arrive during a chat round. A prompt that makes a single `models.infer` call gets [only the completed reply](../crates-harness/harness-runner/src/effect_loop.rs#L1059). Explaining that difference beside the callback example would help someone wondering why their progress display stayed blank.

The [main broker example](harness-client/src/lib.rs#L11) imports from `harness_client`, but [its integration test](harness-client/tests/broker.rs#L14) imports directly from `runvil_client`. Compile the example using the advertised imports and check progress in both kinds of call. Confidence: high, these are small documentation and test changes that exercise the actual Host interface.

## Offering web search

Suppose an application lets a prompt search the web. The application supplies a Brave Search key and a service address. The Web Plugin, an extension that implements the search tool, receives those settings and the search arguments separately. The client sends the request to Brave and gives the Plugin a list of results.

For a direct search, the application can use the same client without a Plugin:

```rust
let client = WebSearchClient::try_new()?;
let service = WebSearchResource::brave(key);
let mut request = SearchRequest::new("Rust release notes");
request.count = Some(5);
let hits = client.search(&service, &request).await?;
```

The API gets an important choice right here. The application can reuse `client` across calls while supplying a different `service` when the user changes accounts.

### Why does the application have to look up the key twice?

Runvil lets an application choose where settings come from. For example, a test can supply its own environment variables and ask `resolve_for_run_with_env` to ignore saved keys. For model requests, the result includes the address and key chosen by those rules.

I supplied a Brave key through that same test environment. `brave_key` came back empty. That's [the documented behavior](runvil-keys/src/store.rs#L663): the field contains only a saved backup key, and only when the environment didn't supply one. The caller must look up the environment key again and find the address separately.

[Agent](../../runvil-agent/crates/agent-host/src/runner.rs#L120) and [Workshop](../../runvil-workshop/crates/workshop/server/src/direct.rs#L181) both do this work. The separate [`effective_base_url`](runvil-keys/src/store.rs#L528) lookup reads the actual process environment and can consult saved settings. It doesn't know which inputs the application supplied on the first call. The two lookups can therefore disagree.

**Proposed:** return the chosen Brave address, optional key and source together, as Runvil already does for Hub downloads. The application can then decide whether to enable search:

```rust
let run = store.resolve_for_run_with_env(include_store, read_env)?;
if let Some(search) = run.brave
    && let Some(key) = search.key
{
    let service = WebSearchResource::brave(key).with_base_url(search.base_url.url())?;
    provide_web_search(&mut resources, move || Some(service.clone()))?;
}
```

This example keeps the service chosen at setup. To pick up account changes during a run, the function passed to `provide_web_search` must look up the current service each time it runs.

Use `SecretString` for the returned key so the application doesn't have to convert a plain string into the type that hides the key when printed. Report an invalid Brave address separately so a user can still run a prompt that only needs a model.

This changes [the stored-key test](runvil-keys/tests/it/main.rs#L552) and both applications. Test a saved key, an environment key, an overridden address and a run that ignores saved settings. Count how often each input is requested and make sure the result stays usable if the environment later changes. Confidence: high, both applications currently repeat the lookup.

### What happens when the user changes the key?

There are two ways to configure the Web Plugin. The difference matters when a user signs out or changes accounts.

- **Settings supplied when the Plugin loads.** If the application supplies a nonempty settings object at startup, [the Web Plugin remembers its search settings](../../runvil-plugin-web/crates/plugin-web/src/web.rs#L174). If that object omits search, the Plugin treats the omission as a decision to withhold search. Later calls can't override either decision.
- **Settings supplied on each call.** If the Plugin starts with an empty settings object, [it reads the current call's resources](../../runvil-plugin-web/crates/plugin-web/src/web.rs#L262). The application can register a function with `provide_web_search(&mut resources, move || current_search())?`. Runvil calls it when a tool call starts. Returning `None` omits search for that call.

An application that needs changes to take effect on the next call needs the second mode. Replacing `RunSetup::resources` changes what the Harness supplies to a run. It doesn't revoke a key the Plugin already received at startup.

The [registration helper](harness-client/src/lib.rs#L100) runs the supplied function on the task that's executing the prompt. It should read a prepared value quickly. The serialized resource includes the actual key, so the Host must trust every Plugin that receives it.

Document these modes together. Test loading with a key, with unrelated settings and with an empty object, then supplying a different key or omitting it on later calls. Keep [the existing duplicate-registration check](harness-client/src/lib-tests.rs#L231). Confidence: high, the Web Plugin explicitly chooses the startup settings first.

### Why does the same typo produce different errors?

Imagine someone enters “USA” in a field that expects a two-letter country code. The correct response is to ask for “US”, whether or not the user has configured search.

The [Web Plugin](../../runvil-plugin-web/crates/plugin-web/src/search.rs#L133) deliberately checks arguments before reading settings:

```rust
let request = SearchRequest::from_args(args)?;
let service = WebSearchResource::from_resources_json(resources)?;
let hits = client.search(&service, &request).await?;
```

I passed `{"query":"topic","country":"USA"}`. The first line accepted it. The last line rejected the same value with `ToolInvalidArguments`. If the user hadn't configured search, the second line would have failed first and hidden the typo.

[`from_args` accepts country codes up to 128 characters long](runvil-client/src/search.rs#L260). [The code that prepares the Brave request](runvil-client/src/search/brave.rs#L103) requires exactly two letters. It also checks language codes and domain names more closely.

**Fix:** give `validate`, `from_args` and `search` one implementation of the input rules. Keep checking at send time because callers can edit the public fields, as the first example does with `count`. Test malformed country, language and website names with valid, missing and broken settings. Each should report the input problem before contacting the server or making another search wait. Confidence: high, this needs a small internal change and the Plugin already calls the functions in the right order.

### Did the search find nothing, or did the reply make no sense?

My local server sent two different successful HTTP responses:

- `{"web":{"results":[]}}` means the search returned an empty list.
- `{"web":{"results":"bad"}}` contains text where the list should be.

Runvil reported a successful search with zero matches in both cases. [The decoder](runvil-client/src/search/brave.rs#L354) treats a field it can't read as an array the same way it treats a missing field. A prompt following [the search documentation](../../runvil-plugin-web/docs/tools/search.md#L3) could conclude that nothing matched when the service actually sent an unreadable answer.

**Fix:** report `ToolBackend` when a present results field has the wrong type. Keep accepting a valid empty list and skipping an individual unusable entry among good ones. Check examples of real empty searches before deciding which missing sections are legitimate. Test empty, missing, null and wrong-type results separately. Confidence: high on wrong types, medium on which fields the service can legitimately omit.

### Why did the Plugin return nothing when Brave found an article?

The Web Plugin leaves PDF links out of its results. I asked the client for one result and had the server return a PDF followed by an ordinary article. The client returned just the PDF. [The Plugin then removes it](../../runvil-plugin-web/crates/plugin-web/src/search.rs#L148). By that point it can't get the article back.

The client already [asks for extra results](runvil-client/src/search/brave.rs#L203) so it can [remove duplicates and limit results from any one site](runvil-client/src/search/brave.rs#L399). The application needs a chance to exclude links before the client counts them.

**Proposed, if the Plugin should return the first usable article:** let it supply its own filter. A direct user of Brave might want PDFs, so that decision belongs to the Plugin.

```rust
let hits = client
    .search_filtered(&service, &request, |hit| !pdf_link(&hit.url))
    .await?;
```

This adds a public operation. If the product treats the requested number strictly as a maximum, documenting the current behavior may be enough. Test one PDF followed by an article and two PDFs followed by an article from the same site. Confidence: medium, the discarded result was real but the product decision determines whether an extra method is worth it.

### When will the next search run?

By default, the client spaces requests using the same key one second apart. Copies of the client remember how long that key has to wait. Changing the server address doesn't clear a delay the service requested. Switching to another key gives the new account its own schedule.

`RateLimit::per_second` and `RateLimit::every` let the caller specify a rate or a delay. `interval()` reports the delay. A resource's `with_max_rps` overrides the client's `with_rate_limit` default. `without_rate_limit` disables shared waits for that client, but an individual search still waits between retries.

The initial wait for a turn happens [before the `with_timeout` clock starts](runvil-client/src/search/brave.rs#L235). The clock includes subsequent attempts. An application that promises a result within 10 seconds of a click needs to time the entire call. [The cancellation tests](runvil-client/src/search-tests.rs#L533) cover what happens to another waiting caller.

There's one useful distinction missing from the result. [Runvil recognizes when a monthly allowance is exhausted](runvil-client/src/retry.rs#L137) and stops retrying. [It then reports the same general error](runvil-client/src/search.rs#L489) as it does after a temporary rate limit. Preserve the reason on `Error` so an application can say whether waiting a few seconds might help. Keep the simpler `SearchFailure` categories for [the Plugin interface](../../runvil-plugin-web/crates/plugin-web/src/search.rs#L184). Test both responses with identical message text. Confidence: medium, the client already knows the distinction, though the current Plugin only uses broad categories.

## Writing a provider adapter

Most applications can use `DirectClient` and leave the details of each provider's messages to Runvil. This section is for the colleague who needs to inspect a provider's JSON, support a new service or send requests using a different HTTP library.

### If two servers speak the same protocol, can they use the same settings?

Consider two servers that accept OpenAI Chat Completions requests. One is OpenAI itself. The other runs a model locally. Both accept a list of messages, but they may expect different fields for an output limit. Even two installations of the same local model can disagree about whether the user can turn reasoning off.

Runvil separates those choices:

- `Dialect` is the format of the messages: OpenAI Chat Completions, OpenAI Responses, Anthropic Messages or Gemini. `as_str()` gives the spelling used in saved settings.
- `ProviderSpec` describes a service's defaults, including its name, usual address, key variable and protocol.
- `Endpoint` identifies the particular installation and account the application chose. Two endpoints can [share a provider description but use different addresses and keys](runvil-providers/src/endpoint.rs#L244).
- `ModelDescriptor` records what a particular model can do at that endpoint. For example, an installation might support less conversation history than the published model maximum.

This separation is worth keeping. `Endpoint::from_provider` selects the usual address. `Endpoint::new` lets the caller name a local installation and specify its address and optional key. `DirectClient::from_endpoint` then selects a model on it.

The shortcut `DirectClient::with_endpoint` deserves a clearer example. Despite its name, it creates a client from scratch and requires a key. [It looks up the supplied name](runvil-client/src/direct.rs#L156) and can pick a built-in provider's settings when the protocol also matches. Giving a custom server a separate name and an explicit `ProviderSpec` makes that choice unambiguous. Confidence: high, callers can already express both cases.

### Which function should turn a request into JSON?

Suppose the application requests a specific amount of reasoning. The server knows what levels it supports, and the application has verified them. Which encoder will use those facts?

- `encode_request(dialect, &request)` knows only the message format. For Chat Completions it uses the generic `max_tokens` field.
- `encode_for_provider(name, dialect, &request)` also knows the provider. It can choose OpenAI's `max_completion_tokens` field, but it uses Runvil's built-in assumptions about the model.
- `endpoint.encode_request(&info, request)` knows which installation will receive the request and can use the capabilities in `info`. This is the one `DirectClient` uses.

[An existing test](runvil-providers/src/translate-tests-reasoning.rs#L50) shows the last two producing different reasoning settings for the same request. Lead [the crate documentation](runvil-providers/src/lib.rs#L1) with the endpoint method, as [the README](runvil-providers/README.md) already does. Put the other two beside examples of inspecting generic formats. Confidence: high, a caller can otherwise choose a function that succeeds while using different settings.

### Why can the first tool call work and the next question fail?

Imagine the model asks the application to read a file. The application receives the request, reads the file and prepares the result. When it sends the next message, Runvil rejects the conversation history.

OpenAI Responses can include extra data that must go back to the original endpoint. Runvil checks the endpoint ID and address before sending that data. The free function `decode_reply` can read a reply from JSON, but it never received the endpoint. It can't establish where the data came from. [The existing test](runvil-providers/src/responses-tests.rs#L69) shows that both decoding and `exchange` succeed. Only the next send reveals the problem.

For a complete JSON reply, use the endpoint on the way back as well as on the way out:

```rust
let body = endpoint.encode_request(&info, request)?;
let json = send_to_provider(body).await?;
let reply = endpoint.decode_reply(info.id().name(), &json)?;
```

Here `send_to_provider` stands for the adapter's own HTTP code. For a reply that arrives as a sequence of events, start with `NativeStream::for_endpoint(&endpoint, info.id().name())?`. It remembers the same information. `NativeStream::new` and the free `decode_reply` remain useful for inspecting test data. Chat Completions has [a separate reader](runvil-client/src/wire/stream.rs#L102) in the client.

Make this choice explicit in both decoder examples. Check that an application can continue a tool conversation after changing models on the same endpoint and that Runvil rejects a change of endpoint ID or address. Confidence: high, Runvil already tests these distinctions for complete JSON replies.

### What should an adapter have to assemble itself?

Today a new adapter needs to know when to call `apply_profile`, `validate_model_info` and `apply_transport_defaults`. The order matters. [Applying a built-in profile](runvil-providers/src/profiles.rs#L29) writes over several fields, so doing it after learning the actual server limits can erase those limits. [The client](runvil-client/src/direct.rs#L42) already knows how to start from built-in information, replace it with verified information and apply local limits last.

**Proposed:** let the adapter start with `let info = endpoint.model_info(name)?;` and share preparation with the client. Keep the deliberate step of confirming that a particular local model supports a reasoning switch. A server that accepts the same JSON might simply ignore that setting. Test a local switch, an Anthropic output limit and an OpenAI model with one supported reasoning level through both paths. Confidence: medium, moving the shared work helps custom adapters but the standard client already handles it.

There's a similar choice in [building the URL](runvil-client/src/direct.rs#L461). Gemini puts the model name and the decision to stream into the URL. `gemini_address` takes those separately from the JSON encoder. A second HTTP adapter could accidentally select the wrong method. If another adapter needs to send these requests, let `endpoint.prepare_stream(&info, request)?` return the matching URL and body together. Retain [the model-path tests](runvil-providers/src/gemini-fields-tests.rs#L112). Confidence: medium, the extra return type is worth introducing only when another sender needs it.

### What if I only want to forward the bytes?

A relay might need to forward a stream exactly as received, including its line endings. `SseSplitter` serves that purpose. A relay can forward each complete event and then any remaining bytes when the response ends:

```rust
let mut splitter = SseSplitter::new();
while let Some(bytes) = next_chunk().await? {
    for frame in splitter.push(&bytes)? {
        forward(frame)?;
    }
}
forward(splitter.take())?;
```

`is_empty` tells the caller whether it has buffered bytes. `with_max_event_bytes` changes the default 16 MiB limit for one event. Exceeding that limit clears the buffer and returns an error. The byte-for-byte guarantee applies to successful input.

In contrast, [the exported `SseEvent` type](runvil-providers/src/sse.rs#L219) has private fields and only an internal reader creates it. Other crates can't use it to read an event. Make that type internal. If raw relays are a supported use, group `sse_data`, `ends_sse_event`, `sse_lines` and `sse_lines_inclusive` with `SseSplitter`. Keep [the tests for split characters and line endings](runvil-providers/src/sse-tests.rs#L137). Confidence: high on hiding the unused type, medium on moving helpers that an external relay might already use.

## A few smaller API choices

These came up while trying the examples. They matter less than the failures above.

### Which list of providers should a settings screen use?

`runvil_providers::ALL_PROVIDERS` lists built-in cloud inference providers. `provider_by_name` looks one up, and `resolve_model_slug` splits a name such as `openrouter/team/model` at the first slash. `DirectClient::new` accepts a provider description directly; `from_slug` is the shorter path when the application already has that text.

The settings screen has a different job. It also needs local servers, web search, downloads and login instructions. `runvil_keys::catalog()` and `find_provider` cover built-ins for that purpose. A `ProviderEntry` says what the service is for (`ProviderKind`), how to check a key (`ProbeKind`) and, where applicable, where to send a user to sign in (`OAuthPkceSpec`). Checking an OpenRouter key, for instance, uses a different operation from sending a question. `model_provider()` converts a model entry into its inference defaults. `CustomDialect` is the same protocol type used by the provider crate.

For a screen that includes the user's custom entries, `list_status()` returns displayable `CredentialStatus` rows. `CredentialSource` tells the screen whether the effective key came from the environment, saved storage or another source. `secret_hint` provides the masked preview. `validate_secret` and `validate_http_base` check input format; only the service can say whether it accepts a key.

Keep the two lists focused on their respective users. [Existing tests](runvil-keys/src/catalog.rs#L147) check the details that must agree. Confidence: high, merging the lists would make a model-only caller deal with unrelated services.

### What does a broker share?

`BrokerConfig::new` takes the available endpoints. `with_model` and `with_role` choose the ones to use. Adding a description with `with_model_info` doesn't select that model. `selector_parts` checks the spelling of a choice; `resolve_model` checks that it identifies a usable destination. `Broker::routes` shows the original selection, model ID and effective endpoint. A broker rejects a remote endpoint without a key, whereas [a direct client can deliberately send an unauthenticated request](runvil-client/src/direct.rs#L313). That difference deserves a note when showing how to move from one model to a broker.

`models()` reads the configured list locally. `model_selection()` supplies the initial choices, and `supports_streaming()` says whether the caller can request previews. Calling `fetch_models()` is the separate, deliberate step that contacts a provider.

Cloning a `DirectClient` shares connections and the schedule for sending requests. `share_pacer_from` also shares both, despite naming only the schedule. For several models, a `BrokerPool` [groups limits by service, port and credential](runvil-client/src/pool.rs#L49). If the provider tells one model to wait, another model using the same account can respect that delay. Confidence: high on showing the pool for multi-model applications, since it handles that decision for the caller.

### Which search helpers are worth keeping?

`WebSearchResource::brave` uses `DEFAULT_BRAVE_BASE_URL` unless `with_base_url` supplies another address. `version` reports the data format and `rate_limit` reads the optional rate. Serializing the resource produces one entry. `from_resources_json` reads the enclosing object and finds that entry under `WEB_SEARCH_RESOURCE`. [`read` is an exact alias](runvil-client/src/search/resource.rs#L102). Prefer the longer name in examples because it tells the reader which JSON to pass. Confidence: medium, the distinction is useful when integrating a Plugin.

`SearchRequest` has optional country, language, domain, age and safety filters. `SafeSearch::Moderate` makes sense without documentation. `SearchFreshness::Pw` means “past week” but makes a Rust caller learn the provider's abbreviation. A name like `PastWeek` would read better while `as_str()` and serialization could keep the existing spelling. Test all four time periods if these names change. Confidence: medium, this is a small readability gain that would require callers to rename variants.

`SearchResults` contains the normalized query and an ordered list of `SearchResult` entries. A user interface can render the title, URL and description, then add the site name, age or extra snippets when available. Keep both URL helpers: [Fetch already has a parsed URL](../../runvil-plugin-web/crates/plugin-web/src/fetch.rs#L132) for `clean_web_url`, while `canonicalize_web_url` accepts text and checks for HTTP or HTTPS. Confidence: high, the two forms match different inputs.

### What does harness-client add?

The [crate exports](harness-client/src/lib.rs#L86) let a Host import the client types it uses directly. Shared requests, replies, errors and traits still come from `runvil_types`. `TokioTimer` implements the Harness timer using Tokio. It needs a running Tokio timer when the wait begins. Cancelling a wait drops the sleep, and `now` uses the normal system clock. Keep that adapter here so applications using a different runtime can supply their own timer. Confidence: high, [the timer tests](harness-client/src/lib-tests.rs#L338) cover the behavior.

## How I checked the review

I reviewed the four crates at runvil-core revision `f4461b5c` on 26 December 2026. I used their public declarations, [the client API listing](runvil-client/public-api.txt), examples, implementations, tests and the application code that calls them.

Eight independent walkthroughs began with the public interface. Here are the first questions and expectations, before checking the implementations:

- **Reading a reply:** Does `finished()` mean I can stop reading? The reviewer expected yes. The two HTTP experiments showed why the answer can still change.
- **Saving a server:** If the key write fails, can I retry just the key? The reviewer expected yes. That works when the definition was saved and the key write is known to have failed before changing anything.
- **Choosing a server:** What if a user gives a server a name that's also a built-in alias? The reviewer expected either an exact match or a setup error. The broker rejects ambiguous choices.
- **Changing providers:** Does a compatible local server inherit a cloud provider's settings? The reviewer expected that only when the caller chooses that provider. The explicit endpoint constructor allows that choice; the shortcut can infer it from the name.
- **Sending a question:** Does a timeout tell me whether the provider began answering? The reviewer expected the same error in either case and automatic retries to stop after acceptance. Both expectations held.
- **Running a prompt:** Does changing the selected model change the next run? The reviewer expected an explicit Default role to win. That is how a fresh run works.
- **Configuring search:** Does reading the run settings give me the effective Brave key and address? The reviewer expected a second lookup. Both applications perform it.
- **Checking search arguments:** Can `search` reject unchanged arguments after `from_args` accepted them? The reviewer expected it couldn't. The three-letter country example showed it can.

### What I ran

The four crates' existing tests passed: 287 tests across 9 binaries. The [live CheapSeek test](harness-client/tests/live.rs#L37) was skipped. Those tests describe the current implementation. The proposed API changes and regression tests in this review haven't been implemented.

I also compiled three small programs against the public APIs. One used an in-memory settings store, a controlled storage implementation, the Gemini decoder and the client configuration methods. Two used a local HTTP server and the actual Rust client. The first HTTP program tested chunked transfer encoding, model listing, HTTP 403 and search results. The second repeated the reply tests with a fixed body length. These were separate diagnostic programs, not new tests in the repository.

For anyone adding the Gemini regression test, the first response body consisted of these two events. Each line beginning with `data:` ended with two newline characters:

```text
data: {"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]}

data: {"usageMetadata":{"promptTokenCount":2,"candidatesTokenCount":4,"totalTokenCount":6}}
```

For the malformed reply, I replaced the second event with `data: {"candidates":[{"finishReason":"STOP"}]}` and kept the two trailing newlines.

### What I checked by reading code

[Agent](../../runvil-agent/Cargo.toml#L21), [Workshop](../../runvil-workshop/Cargo.toml#L26) and [the Web Plugin](../../runvil-plugin-web/Cargo.toml#L16) depend on Core revision `63c57582`. I compared that revision with the one reviewed here. The four client crates, shared types, cited Harness runner files and journal code that stores model replies were identical. Links to those applications assume sibling checkouts.

I followed the application calls in source. I didn't run the applications end to end, contact live model providers, force failures in the operating system's credential store or test writes by two separate processes.
