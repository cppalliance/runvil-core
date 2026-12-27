# harness-client

Pass a configured `Broker` straight to the Harness. This crate re-exports it from `runvil-client` and supplies `TokioTimer` for Hosts on Tokio. Fresh runs take their choices from `runvil_types::InferenceBroker`. For standalone calls, see [shared inference](../../docs/inference.md).

## Share direct models across Hosts

Keep one `BrokerPool` across runs to share HTTP connections and rate limits. Supply programmatic endpoints or use `let endpoints = keys.endpoints()?;` with a `runvil_keys::KeyStore`. The same broker works for ordinary and journaled runs. `Launch.model` is a display label.

```rust
use std::sync::Arc;
use harness_client::{BrokerConfig, BrokerPool, TokioTimer};
use runvil_harness::RunSetup;
use runvil_types::ModelRole;

let pool = BrokerPool::default();
let config = BrokerConfig::new(endpoints)
    .with_model("gemini/gemini-2.5-pro")
    .with_role(ModelRole::Fast, "gemini/gemini-2.5-flash");
let broker = pool.prepare(config, None)?;
let timer = Arc::new(TokioTimer);
let ordinary = RunSetup::new(recorder, broker.clone(), timer.clone());
let recorded = session.setup(broker.clone(), timer);
```

Pro answers by default even though Flash sorts first. `Broker` validates just the selected routes and lists them locally. Use `Client::fetch_models` for live discovery. For stored roles, `keys.resolve_for_run(true)?` also returns role selectors and invalid endpoint IDs. Check the selected IDs before binding those roles.

The broker supplies each role's actual model profile. To describe a particular deployment, use `BrokerConfig::with_model_info(info)`, `with_context_window(id, limit)` or `with_max_output(id, limit)` before preparation. See [deployment facts](../../docs/inference.md#supply-deployment-facts) for local models. A prompt can derive a one-call handle with `models.get("strong", {effort = "highest"})`. A loop keeps the requested settings. The journal records the request and, when known, its locally resolved settings. A new live round can resolve `highest` to a different level after a model change.

On a key or role change, use `pool.prepare(config, Some(&broker))?` to refresh the default or `pool.prepare(config, None)?` for a request-local override. Serialize the credential read through publication and release the lock before inference. Active runs keep the original broker. If validation fails, report it to the new run.

String selectors use the refreshed endpoints. A `Model` passed to `with_model` or `with_role` keeps its own endpoint, key and HTTP limits until you replace the handle. `BrokerConfig::with_request_limits` sets the per-receive timeout and response byte cap for selectors only (defaults: 120 seconds and 16 MiB). The token caps `with_context_window` and `with_max_output` apply to either choice by exact `ModelId`.

HTTP 401 and 403 set the error reason to `provider_rejected_key`, with the key variable in `Name` and the selector in `Path`. Correct the credential for subsequent runs. A live failure may follow tools that already changed data.

## Configure a single model

For a single model, give `Model::from_endpoint` an `Endpoint` and the upstream model name. The endpoint supplies the routing ID, provider, API root and optional key. For a built-in provider at its usual address, use `Model::from_slug("openai/gpt-5.4-mini", key)?`. For a configured route such as OpenAI Responses, use `Model::resolve(&endpoints, "openai-responses/gpt-5.4-mini")?`. See [choosing an endpoint](../../docs/inference.md#ask-a-question) for custom servers.

```rust
use std::sync::Arc;
use harness_client::{Model, TokioTimer};
use runvil_harness::RunSetup;

let client = Model::from_endpoint(endpoint, model)?
    .with_request_limits(receive_timeout, max_response_bytes);
let broker = Arc::new(client);
let setup = RunSetup::new(recorder, broker.clone(), Arc::new(TokioTimer));
```

`with_request_limits` takes a `Duration` and a `NonZeroU64`. Share the configured `Arc` across Hosts to reuse the connection pool and pacing. `RunSetup::streaming` receives live text and reasoning previews for each `models.loop` round. Lua's `models.infer` returns only the finished reply. The Harness waits for `infer` to succeed before the Engine acts on any calls.

## Change one role for a run

`RunSetup::new` copies the ready broker's role bindings. To change the default while keeping `Fast` and other bindings, edit that map in place:

```rust
let mut setup = RunSetup::new(recorder, broker, timer);
setup.role_models.insert(ModelRole::Default, id);
```

`setup.role_models(bindings)` replaces the whole map. The Harness resolves each binding by exact `ModelId`. For `default` it uses the explicit binding first, then `setup.selected_model(id)`, then the first catalog entry. A missing ID fails the run only if the Harness looks it up.

Deferred journal setup starts with an empty map. Leave it empty to inherit the broker's roles when live work starts. Even one insertion replaces the resolved broker's entire role map, so supply every binding you want to keep.

## Test direct inference

The required `live` job runs [hello.md](../../prompts/hello.md) through the Harness and a keyless `Model`. [CheapSeek](https://github.com/cppalliance/cheapseek) serves OpenAI-compatible Chat Completions on loopback. To repeat the test, start CheapSeek, set `CHEAPSEEK_BASE_URL` to the API root it prints (including `/v1`), and run:

```sh
cargo nextest run --locked -p harness-client --test live --run-ignored only --no-tests fail -E 'test(=a_host_runs_hello_directly_against_cheapseek)'
```

## Restore a run before opening connections

Use `session.setup(broker.clone(), timer)` for a start, resume or fork with a ready broker. To defer opening a broker, supply an `Arc` implementing `runvil_harness::harness::LiveServices`. When `session.replay_ready()?` is true, use `session.setup_deferred(services, timer)?` instead. Readiness depends on prepared Packs and startup settings, even before the first record. Fresh runs, forks at record zero and resumes interrupted before preparation need a ready broker.

For replay, `LiveServices::local_models()` supplies the current role descriptors and catalog from memory. Its default gives Lua an empty list for `models.available()`. `BrokerConfig::local_models()` can resolve current selectors to a `ModelSelection` and `ModelCatalog` without reading credentials, building clients or contacting a provider. With a ready broker the Harness uses its `local_catalog()` and the setup's selections.

Recorded choices and answers replay offline. Once the prefix and stops match, the first live render or model round uses the ready broker or awaits `services.resolve_broker()` for the current broker. Live requests share its catalog. A role uses today's assignment even for an unanswered request at the cutoff. A catalog handle keeps the model Lua selected. New requests can send prior conversation content to the current provider. The client checks compatibility with private and signed history before sending.

Deferred services also supply `prepare_tool` and `prepare_render`. With a ready broker, `RunSetup::live_services` installs just those hooks. See the [setup example](../../docs/inference.md#restore-a-journaled-run).

## Offer web search to Plugins

`provide_web_search` registers a Brave Search resource in `HostResources`. Every Plugin that receives it can read the key. A Host can set defaults with `HostBuilder::with_resources` or replace them for one execution with `RunSetup::resources`. Every contract Plugin tool call in that execution receives the address and any key the selected reader supplies when the call starts. An empty replacement withholds the defaults even when Hosts share a `PluginSet`.

The reader can rotate the endpoint and key together or return `None` to omit search for one call. Brave requires a key and uses `DEFAULT_BRAVE_BASE_URL` unless the entry supplies `base_url`. The resource accepts an optional positive `max_rps`. Supplied URLs must use HTTP or HTTPS and exclude credentials, queries and fragments.
