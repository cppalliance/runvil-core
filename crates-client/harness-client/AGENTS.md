# harness-client

- `DirectBroker`, `DirectClient`, `GatewayBroker`, `GatewayClient`, `GatewayEndpoint`, `RateLimit`, `SearchRequest`, `SearchResult`, `SearchResults`, `SecretString`, `WebSearchClient`, and `WebSearchResource` wrap or re-export `runvil-client`. No code here shapes a chat request body, because `runvil-types`'s `build_request_body` is the one place that does.
- Every `Completion` and `ToolCall` is built through `runvil-types`'s constructors, so the checks run on each reply.
- Credentials stay inside `SecretString` and `WebSearchResource`; `provide_web_search` and `provide_gateway_resources` serialize the `"runvil/web-search"` entry through `WebSearchResource` without calling `expose_secret` in this crate.
