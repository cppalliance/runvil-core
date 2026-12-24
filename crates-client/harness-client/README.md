# Harness gateway client

This crate is the standard way a Host connects the Harness to the Runvil gateway. It supplies the inference broker that runs each model round through the gateway, which can stream a reply to the Host as it forms. Its `TokioTimer` is the stock timer of a Host that runs on tokio. Its wire code opens no connections and reads no clocks, so another broker can reuse it, and credentials never appear in logs or error text.

`provide_gateway_resources` registers the gateway's web search in `HostResources`. A Host can set defaults with `HostBuilder::with_resources` or replace them for one execution with `RunSetup::resources`. Every contract Plugin tool call in that execution receives the address and key if the selected reader supplies them when the call starts. An empty replacement withholds the defaults even when Hosts share a `PluginSet`.
