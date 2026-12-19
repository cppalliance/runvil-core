# harness-client

- `GatewayBroker`, `GatewayClient`, `GatewayEndpoint`, and `SecretString` are re-exported from `runvil-client`. No code here shapes a request body, because `runvil-types`'s `build_request_body` is the one place that does.
- Every `Completion` and `ToolCall` is built through `runvil-types`'s constructors, so the checks run on each reply.
- `expose_secret` is called in `provide_gateway_resources` only.
