---
name: Direct Brave Search
overview: Remove Agent’s loopback Brave Search proxy. Let the loaded Web Plugin share one limiter per Brave key across Hosts and prompts, using the existing Core client and two Tokio workers.
todos:
  - id: brave-contract
    content: Capture search-only concurrency, rotation, retries and cancellation with Core, Web and Agent mocks.
    status: in_progress
  - id: brave-pacing
    content: Make the Plugin-owned Core client enforce one shared spacing and cooldown deadline per Brave key, including retries.
    status: pending
  - id: brave-plugin
    content: Verify shared Web Packs, isolation, redaction and unchanged runtime behavior, then pin Web to Core.
    status: pending
  - id: brave-cutover
    content: Pass the direct resource through Agent, retire the MCP search proxy and preserve credential and replay behavior.
    status: pending
  - id: brave-verification
    content: Review the three caller tasks against all six criteria, update documentation and verify all eight workspaces and aligned Git pins.
    status: pending
isProject: false
---

# Direct Brave Search through the Web Plugin

## Caller contract
Agent resolves the run’s credentials and settings. The Web Plugin owns the shared search client. Core’s `WebSearchClient` validates requests, spaces attempts, handles retries and returns cleaned results or a tool error. **One Brave key, one limiter** across all Hosts and prompts sharing that Plugin instance.

The direct path already works: [Agent routing](runvil-agent/crates/agent-host/src/runner/broker.rs) builds `WebSearchResource::brave(key)`, [Harness](runvil-core/crates-client/harness-client/src/lib.rs) supplies it through `provide_web_search`, and [Web](runvil-plugin-web/crates/plugin-web/src/search.rs) calls `client.search(&resource, &request)`. Today MCP replaces that resource with a loopback URL and bearer. Remove the substitution. Keep the version 1 resource, Plugin ABI, Lua interface, Gateway support, fetch behavior and two Tokio workers.

## Caller-first review
Apply the [review guide](vibelight/review%20guide.md) to the same three tasks before and after implementation. Record these initial expectations and the source checks that changed them:

- **Routine: five jobs search with one key.** Does each Host create another limiter? I expected sharing. [PluginSets](runvil-agent/crates/agent-host/src/runner/plugin_sets.rs) caches the linked Web load, and [Web::new_pack](runvil-plugin-web/crates/plugin-web/src/web.rs) clones its client. The existing lifetime is sufficient.
- **Recovery: Brave says to wait.** Does the next attempt, including a retry, honor the cooldown? I expected yes. [Brave execution](runvil-core/crates-client/runvil-client/src/search/brave.rs) updates cooldown only if this call will retry. Retries bypass the initial slot check, and [slot reservation](runvil-core/crates-client/runvil-client/src/search.rs) charges callers that cancel while waiting.
- **Change: rotate A to B while A is cooling.** Does the limit follow the key? I expected yes. The client shares one slot across keys and Gateway traffic, while the [proxy](runvil-agent/crates/agent-mcp/src/search_proxy.rs) splits one key by URL and rate and reads the store again on each search. Neither matches the contract.

## Implementation and tests
1. **Pin behavior with local mocks first.** In [Core search tests](runvil-core/crates-client/runvil-client/src/search-tests.rs), use paused time and record actual sends. In parallel extend [Web’s two-Pack test](runvil-plugin-web/crates/plugin-web/src/web-tests-search.rs) and [Agent’s five-job fixture](runvil-agent/crates/agent-mcp/tests/mcp_server.rs). Include search-only jobs behind a common start signal so model pacing cannot make a broken search limiter look correct. Check adjacent sends at 5 RPS, request count, direct Brave headers and responsive MCP control calls.
2. **Keep pacing private to the existing client.** In [search.rs](runvil-core/crates-client/runvil-client/src/search.rs), share only the live spacing and cooldown deadlines for each Brave key fingerprint across clones. Reuse the existing SHA-256 dependency. Prune expired state on use. Keep HTTP pools shared and Gateway timing separate. Use the key alone for Brave identity: a changed URL or rate cannot reset a cooldown. A new key proceeds independently, and switching back to A respects A’s remaining wait. No second global cap, public pool, process singleton or per-run client.
3. **Pace actual attempts.** Validate before waiting. Check the current deadline on every wake and advance spacing only when admitting a send. Release the lock before sleeping or doing I/O. Each admitted attempt sets the next minimum interval; changing RPS cannot shorten a wait already imposed. Preserve the 1 RPS default, explicit overrides and disabled pacing. Route retries through the same check. Record supported 429 and 503 header delays before reading the body, even on timeout, cancellation or terminal failure. Keep [retry policy](runvil-core/crates-client/runvil-client/src/retry.rs) separate: preserve two retries, the 10-second retry threshold, the 30-second exchange budget and immediate monthly-quota failure. Test a 35-second hint that stops this call but delays the next, competing retries, unreadable bodies and cancellation before admission. Preserve redirect credential stripping and error redaction.
4. **Switch Agent to the direct resource.** First prove Web sharing and rotation. Simplify `direct_search` and its fresh and [pinned callers](runvil-agent/crates/agent-host/src/runner/live.rs). Remove `SharedRuntime` proxy configuration, [MCP’s handler, route, search token and state](runvil-agent/crates/agent-mcp/src/server.rs), [module registration](runvil-agent/crates/agent-mcp/src/lib.rs), the proxy source and its [MCP-only dependency](runvil-agent/crates/agent-mcp/Cargo.toml). Preserve daemon shutdown authentication, loopback checks, rate validation and option forwarding. Verify the retired route returns 404.
5. **Prove credential and replay behavior.** Preserve explicit, environment and stored precedence, environment-only jobs, and missing-key and offline behavior. Active runs keep their search resource; the next job sees rotation or removal. [Recorded prefixes](runvil-agent/crates/runvil-agent/tests/it/journal_and_inspect.rs) must replay with an unreadable vault and zero requests. A live suffix resolves credentials lazily, honors the recorded rate unless overridden, verifies the [recorded endpoint](runvil-agent/crates/agent-host/src/runner/metadata.rs) and sends exactly once. Reject a changed deployment before sending. Test credentials and private URL paths against diagnostics, traces, journal metadata and MCP errors.

## Tradeoff and final review
The proxy gave Plugins a daemon bearer and refreshed credentials on each search. Direct MCP runs now match CLI runs: every trusted Plugin receiving the resource can read the Brave key. Document this boundary and the change in rotation timing in [CLI help](runvil-agent/crates/runvil-agent/src/cli.rs), [CLI docs](runvil-agent/docs/cli.md), [Agent guidance](runvil-agent/AGENTS.md) and [Web help](runvil-plugin-web/docs/tools/search.md). Keep the existing trust model.

Repeat the six checks: **vocabulary** stays at resource, request and result; **discoverability** gives CLI and MCP one direct path; **information hiding** documents clone sharing, rotation and cancellation; **composition** passes the same resource through the Harness; **locality** keeps retry changes in Core; **amortization** verifies independent Hosts share one decision per send. Count caller decisions on the three tasks. Agent should lose proxy selection, bearer setup, client caching, a second credential lookup and HTTP error translation. Record any remaining implementation lookups.

## Delivery
Run the eight-workspace check, test and Clippy workflows from [Agent](runvil-agent/CONTRIBUTING.md). Verify Core with discovery on and off, Web’s release library, and locked tests, strict lints, formatting and docs in dependency order. Pair tests and documentation with each linear local commit: Core, Web pinned to Core, then Agent pinned to both. Confirm a single Core revision in Agent. Keep the current branches and leave publication separate.

Confidence: high. The existing Plugin lifetime and resource contract already support the direct path. The timing and rotation tests are the acceptance criteria for removing the proxy.