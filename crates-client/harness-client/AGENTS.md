# harness-client

- Pass a ready `Broker`, `DirectClient` or `GatewayClient` to `RunSetup::new` in an `Arc`. For deferred journal setup, return the actual broker from `LiveServices::resolve_broker` for the saved `ModelId`. Keep tool and render preparation independent.
- Use `InferenceBroker::infer` for both routes. Keep `InferenceRequest` and `InferenceResponse` validation in `runvil-types` and protocol translation in the client crates. Treat events as previews. Authorize only `pending_calls()` from a successful turn and preserve the complete exchange with `exchange(results)`.
- Credentials stay inside `SecretString` and `WebSearchResource`; `provide_web_search` and `provide_gateway_resources` serialize the `"runvil/web-search"` entry through `WebSearchResource` without calling `expose_secret` in this crate.
