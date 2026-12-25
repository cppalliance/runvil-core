# harness-client

Pass a configured `Broker` straight to the Harness. This crate re-exports it from `runvil-client` and supplies `TokioTimer` for Hosts on Tokio. Fresh runs take their choices from `runvil::harness::InferenceBroker`. For standalone calls, see [shared inference](../../docs/inference.md).

## Share direct models across Hosts

Supply programmatic endpoints or use `let endpoints = keys.endpoints()?;` with a `runvil_keys::KeyStore`. The same broker works for ordinary and journaled runs. Leave `Launch.model` unset for direct inference.

```rust
use std::sync::Arc;
use harness_client::{Broker, BrokerConfig, TokioTimer};
use runvil::{RunSetup, model::ModelRole};

let config = BrokerConfig::new(endpoints)
    .with_model("gemini/gemini-2.5-pro")
    .with_role(ModelRole::Fast, "gemini/gemini-2.5-flash");
let broker = Arc::new(Broker::new(config)?);
let timer = Arc::new(TokioTimer);
let ordinary = RunSetup::new(recorder, broker.clone(), timer.clone());
let recorded = session.setup(broker.clone(), timer)?;
```

Pro answers by default even though Flash sorts first. `Broker` validates just the selected routes and lists them locally. Use `DirectClient::fetch_models` for live discovery. For stored roles, `keys.resolve_for_run(true)?` also returns role selectors and invalid endpoint IDs. Check the selected IDs before binding those roles.

The broker supplies each role's actual model profile. To describe a particular deployment, use `BrokerConfig::with_model_info(info)`, `with_context_window(id, limit)` or `with_max_output(id, limit)` before preparation. See [deployment facts](../../docs/inference.md#supply-deployment-facts) for local models. A prompt can derive a one-call handle with `models.get("strong", {effort = "highest"})`. The Harness uses the same resolved controls through the tool loop, and a journal saves both the requested and effective settings.

On a key or role change, `broker.reconfigured(config)?` prepares a replacement. Serialize the credential read through publication and release the lock before inference. Active runs keep the original broker. If validation fails, report it to the new run. Applications with request-local overrides can keep a `BrokerPool` from startup and use `pool.prepare(config, None)?` for an override or `pool.prepare(config, current.as_ref())?` to refresh their default. This shares connections and credential quotas even if an override runs first.

HTTP 401 and 403 set the error reason to `provider_rejected_key`, with the key variable in `Name` and the selector in `Path`. Correct the credential for subsequent runs. A live failure may follow tools that already changed data.

## Choose a client

For a direct connection, give `DirectClient::from_endpoint` an `Endpoint` and the upstream model name. The endpoint supplies the routing ID, provider, API root and optional key. For a built-in provider at its usual address, `DirectClient::from_slug("provider/model", key)?` takes a provider slug and a `SecretString`.

```rust
use std::sync::Arc;
use harness_client::{DirectClient, TokioTimer};
use runvil::RunSetup;

let client = DirectClient::from_endpoint(endpoint, model)?
    .with_request_limits(receive_timeout, max_response_bytes);
let broker = Arc::new(client);
let setup = RunSetup::new(recorder, broker.clone(), Arc::new(TokioTimer));
```

For a Gateway, use `GatewayClient::new(endpoint, key)` or `GatewayClient::keyless(endpoint)` for a loopback Gateway that accepts keyless requests. The API root includes `/v1`. The server must support [the inference protocol](../../docs/inference.md#gateway-wire-contract) at `POST /v1/infer`.

Discovery uses `GET /v1/models`. `GatewayClient::fetch_models` keeps entries with sparse metadata. Select models for the Harness from `InferenceBroker::models`, which skips entries that omit `context` and requires a positive `context` and a `thinking` mode for the rest.

Both clients take a `Duration` and a `NonZeroU64` in `with_request_limits`. Share the configured `Arc` across Hosts to reuse the connection pool and pacing. `RunSetup::streaming` receives live text and reasoning deltas with the local round. The Harness waits for `infer` to succeed before the Engine acts on any calls.

The direct client lists one model, `broker.model_id()` in the example. The Gateway lists its catalog. To pick a Gateway model, call `setup.selected_model(ModelId::gateway(name)?)` with `runvil::model::ModelId`. The Harness resolves each explicit `role_models` binding by exact ID. For `default` it uses the explicit binding first, then `selected_model`, then the first catalog entry. A missing ID fails the run only if the Harness looks it up. An explicit `default` makes the Harness skip the selected ID.

## Test direct inference

The required `live` job runs [hello.md](../../prompts/hello.md) through the Harness and a keyless `DirectClient`. [CheapSeek](https://github.com/cppalliance/cheapseek) serves OpenAI-compatible Chat Completions on loopback. To repeat the test, start CheapSeek, set `CHEAPSEEK_BASE_URL` to the API root it prints (including `/v1`), and run:

```sh
cargo nextest run --locked -p harness-client --test live --run-ignored only --no-tests fail -E 'test(=a_host_runs_hello_directly_against_cheapseek)'
```

The [Gateway tests](tests/live.rs) run separately on request against a server supporting `POST /v1/infer`. The local-and-cloud test can incur provider charges.

## Restore a run before opening connections

Use `session.setup(broker.clone(), timer)?` when a broker is ready. A fresh run or a fork at record zero takes the broker's selection and discovers its catalog. `Launch.model` replaces the selected ID with a Gateway name and preserves explicit roles. For direct inference leave it unset and use the broker's selection or an exact ID on the setup.

On resume the journal restores the requested choices and skips `model_selection()`. If the run stopped before the journal saved the catalog, supply a ready broker so the Harness can call `models()` again. This can happen before the first record.

When `session.recorded_models()?` returns `Some`, both setup forms restore the catalog and roles and skip discovery. This includes forks with a recorded prefix and resumes after the snapshot was saved, even at record zero. To create the broker only when needed, give the session an `Arc` implementing `runvil::harness::LiveServices`:

```rust
let setup = session.setup_deferred(services, timer)?;
let report = runvil::Harness::new(host, prompt, setup).run().await?;
let text = report.result?;
```

`resolve_broker` receives the exact saved `ModelId` only after replay permits a live round. Check the deployment and return the configured broker itself. The Harness calls `infer` on that broker. The services also supply `prepare_tool` and `prepare_render`. With a ready broker, `RunSetup::live_services` installs just those hooks. Check `run().await?` for recording or history errors, then `report.result?` for the prompt's outcome.

## Offer web search to Plugins

`provide_gateway_resources` registers a keyed Gateway's web search in `HostResources`. Use `provide_web_search` for a keyless loopback Gateway or direct Brave Search. A Host can set defaults with `HostBuilder::with_resources` or replace them for one execution with `RunSetup::resources`. Every contract Plugin tool call in that execution receives the address and any key the selected reader supplies when the call starts. An empty replacement withholds the defaults even when Hosts share a `PluginSet`.

The reader can rotate the endpoint and key together or return `None` to omit search for one call. A Gateway entry supplies the complete search `url`. Brave requires a key and uses `DEFAULT_BRAVE_BASE_URL` unless the entry supplies `base_url`. Both accept an optional positive `max_rps`. Supplied URLs must use HTTP or HTTPS and exclude credentials, queries and fragments.
