# harness-client

- Pass a ready `Broker` or `Model` to `RunSetup::new` in an `Arc`. For deferred journal setup, supply the current in-memory choices through `LiveServices::local_models` and the current broker through `LiveServices::resolve_broker`. Keep tool and render preparation independent.
- Use `InferenceBroker::infer` for every provider. Keep `InferenceRequest` and `InferenceResponse` validation in `runvil-types` and protocol translation in the client crates. Treat events as previews. Authorize only `pending_calls()` from a successful turn and preserve the complete exchange with `exchange(results)`.
- Credentials stay inside `SecretString` and `WebSearchResource`; `provide_web_search` serializes the `"runvil/web-search"` entry through `WebSearchResource` without calling `expose_secret` in this crate.
