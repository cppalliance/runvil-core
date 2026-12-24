# harness-client

- Pass a configured `DirectClient` or `GatewayClient` to `RunSetup::new` in an `Arc`. Both implement the shared `InferenceBroker` trait. Keep request construction in `runvil-types` and protocol translation in the client crates.
- Every `Completion` and `ToolCall` is built through `runvil-types`'s constructors, so the checks run on each reply.
- Credentials stay inside `SecretString` and `WebSearchResource`; `provide_web_search` and `provide_gateway_resources` serialize the `"runvil/web-search"` entry through `WebSearchResource` without calling `expose_secret` in this crate.
