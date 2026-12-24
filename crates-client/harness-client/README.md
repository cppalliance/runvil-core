# harness-client

Pass a configured `Broker` straight to the Harness. This crate re-exports it from `runvil-client` and supplies `TokioTimer` for Hosts on Tokio. Each run takes its choices from `InferenceBroker`, defined in `runvil-types` and re-exported by `runvil::harness`.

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

For a Gateway, use `GatewayClient::new(endpoint, key)` or `GatewayClient::keyless(endpoint)` for a loopback Gateway that accepts keyless requests. Both clients take a `Duration` and a `NonZeroU64` in `with_request_limits`. Share the configured `Arc` across Hosts to reuse the connection pool and pacing. Each run sets its own streaming callback and has its own cancellation handle.

The direct client lists one model, `broker.model_id()` in the example. The Gateway lists its catalog. To pick a Gateway model, call `setup.selected_model(ModelId::gateway(name)?)` with `runvil::model::ModelId`. An explicit `default` in `role_models` takes priority over `selected_model`. The Harness picks the first catalog entry only when both are omitted. An unknown ID fails the run.

For a journaled run, pass the same handles to `session.setup(broker.clone(), timer)?`. On a fresh run `Launch.model` is a Gateway name. With a direct client, leave it unset and use the client's default or select `broker.model_id().clone()` on the setup. The Harness replays recorded rounds from the saved catalog, bindings and answers. Only live rounds call the client. Check `harness.run().await?` for recording or history errors, then `report.result?` for the prompt's outcome.

## Offer web search to Plugins

`provide_gateway_resources` registers a keyed Gateway's web search in `HostResources`. Use `provide_web_search` for a keyless loopback Gateway or direct Brave Search. A Host can set defaults with `HostBuilder::with_resources` or replace them for one execution with `RunSetup::resources`. Every contract Plugin tool call in that execution receives the address and any key the selected reader supplies when the call starts. An empty replacement withholds the defaults even when Hosts share a `PluginSet`.
