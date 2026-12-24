---
name: Shared Core inference broker
overview: Move multi-endpoint inference into Core. One configured broker supplies model choices and shared transport to concurrent Hosts. Each run keeps its first live configuration through completion.
todos:
  - id: broker-baseline
    content: Capture caller behavior for defaults, direct routing, limits, recovery and replay with local mocks.
    status: in_progress
  - id: broker-config
    content: Resolve selectors to exact routes and transfer the selected model and roles through ordinary and journaled setup.
    status: pending
  - id: shared-transport
    content: Share HTTP and pacing across Hosts, preserving request limits and unexpired cooldowns under eviction pressure.
    status: pending
  - id: broker-refresh
    content: Serialize refresh through publication and verify rotation, removal, failed refresh and request-local overrides.
    status: pending
  - id: agent-adoption
    content: Migrate Agent's fresh and pinned routes with separate validation timing. Retire the old composite and pacer cache.
    status: pending
  - id: broker-verification
    content: Compare the same caller tasks using all six interface criteria, then verify sibling and pinned builds.
    status: pending
isProject: false
---

# Shared Core inference broker

## Caller contract
The application supplies endpoints and model choices once. Core resolves them, routes each round, and shares connections and quota state across Hosts. Agent owns one default `Arc<Broker>` for its single-user process. The same Core API works with programmatic endpoints, independently of Agent, the Harness and credential storage.

**Routine task:** Run Gemini Pro by default and use Flash for `fast`. The caller should not need to know which model sorts first or copy role bindings into a second object.

```rust
let config = BrokerConfig::new(endpoints)
    .with_model("gemini/gemini-2.5-pro")
    .with_role(ModelRole::Fast, "gemini/gemini-2.5-flash");
let broker = Arc::new(Broker::new(config)?);
let setup = RunSetup::new(recorder, broker.clone(), timer);
```

## Public declarations
Proposed [runvil-client](runvil-core/crates-client/runvil-client/src/lib.rs) surface. A selector is input text. `ModelId` is the resolved identity used for dispatch. Keep the configuration fields private and validate the complete set in `Broker::new`.

```rust
impl BrokerConfig {
    pub fn new(endpoints: Vec<Endpoint>) -> Self;
    pub fn with_model(self, selector: impl Into<String>) -> Self;
    pub fn with_role(self, role: ModelRole, selector: impl Into<String>) -> Self;
    pub fn with_request_limits(self, receive_timeout: Duration, max_bytes: NonZeroU64) -> Self;
}
impl Broker {
    pub fn new(config: BrokerConfig) -> Result<Self, Error>;
    pub fn reconfigured(&self, config: BrokerConfig) -> Result<Self, Error>;
}
```

**Transfer selection once.** [RunSetup::new](runvil-core/crates-harness/harness-runner/src/harness.rs) currently initializes both selection fields empty. The existing `models()` method conveys a catalog, not role assignments. Add one provided, synchronous, in-memory method to [InferenceBroker](runvil-core/crates/runvil-types/src/broker.rs). `Broker` returns its resolved choices; existing clients and custom brokers inherit the empty default.

```rust
#[derive(Clone, Debug, Default)]
pub struct ModelSelection {
    pub selected_model: Option<ModelId>,
    pub role_models: BTreeMap<ModelRole, ModelId>,
}

// Provided method on InferenceBroker
fn model_selection(&self) -> ModelSelection { ModelSelection::default() }
```

`RunSetup::new` takes both fields from that method. Preserve explicit setup overrides and the Harness's existing precedence: default role, selected model, first catalog entry. [Session::setup](runvil-core/crates/runvil-journal/src/session.rs) must preserve these defaults when `Launch.model` is unset. Keep the fresh Gateway name behavior. [Agent setup](runvil-agent/crates/agent-host/src/runner.rs) must not overwrite direct choices with `None` or an empty map. Recorded prefixes restore the archived selection and catalog. Selection access must never open a store, list remote models or initialize a transport.

This adds one default trait method so both existing constructors work correctly. Re-export the shared vocabulary through the current client and Harness paths. Keep `GatewayClient` and `OfflineBroker` as separate implementations. Live provider discovery remains an explicit operation.

## Implementation and commit order
1. **Establish the baseline.** Exercise [Agent routing](runvil-agent/crates/agent-host/src/runner/broker.rs), [direct clients](runvil-core/crates-client/runvil-client/src/direct-tests.rs) and [edited forks](runvil-agent/crates/runvil-agent/tests/it/archive_replay.rs) with local mocks. Record actual destinations, model order, role choices, request counts, limits, errors and cancellation. Write the caller tests before replacing the implementation.
2. **Resolve direct routes in Core.** Add [broker.rs](runvil-core/crates-client/runvil-client/src/broker.rs). Require at least one routable selection or role. Resolve aliases against [endpoints](runvil-core/crates-client/runvil-providers/src/endpoint.rs), preserving nested names. Keep the requested selector, effective deployment and [ModelId](runvil-core/crates/runvil-types/src/catalog.rs) distinct. With the stock RunPod root, `runpod/a/team/m` targets deployment `a` and upstream `team/m`. A configured root keeps the entire upstream name. Reject different deployments that resolve to one ID before attaching transport. Deduplicate identical routes. Dispatch by exact `binding.id()`. `models()` returns only the configured models in existing ID order with their metadata.
3. **Share transport independently of models.** Reuse [direct.rs](runvil-core/crates-client/runvil-client/src/direct.rs), [TokenRatePacer](runvil-core/crates-client/runvil-client/src/pacer.rs) and [retry rules](runvil-core/crates-client/runvil-client/src/retry.rs). Acquire shared HTTP resources before client construction. Distinguish destination identity from quota identity: normalized service and credential fingerprint, preserving RunPod grouping and keyless port isolation. Set authentication per request from its snapshot. Cache transport state rather than credential-bearing client leaders. Bound idle retention, but protect active permits, unexpired quota windows and cooldowns even after the final caller drops.
4. **Publish immutable replacements.** `reconfigured` validates a new snapshot and shares unaffected resources. Serialize default resolution from the credential read through publication, including concurrent first use. Locking only the final swap allows an old read to overwrite a newer key. Release the refresh gate before inference. Reuse the current `Arc` when unchanged. A failed refresh fails the requesting run; removal blocks new work on that credential. Active runs retain their original routes, keys, limits and roles through all rounds and retries.
5. **Adopt in Agent.** [SharedRuntime](runvil-agent/crates/agent-host/src/runner/broker.rs) lazily owns the default broker. Preserve CLI, environment and stored precedence, optional-role handling, Gateway selection, offline runs and redaction. Use [KeyStore::resolve_for_run](runvil-core/crates-client/runvil-keys/src/store.rs) for saved roles and route-specific failures. Keep `keys.endpoints()` for explicit configured lists. Share transport even when the first jobs use [MCP overrides](runvil-agent/crates/agent-mcp/src/tools.rs); their models, roles and `no_keyring` policy stay local. An environment-only job must not inherit stored credentials. Keep the [Core default](runvil-core/crates-client/runvil-client/src/transport.rs) of 120 seconds per receive and Agent's 300 seconds and 16 MiB cap on both fresh and pinned requests. Preserve structured credential diagnostics for 401/403 and existing [CLI recovery](runvil-agent/crates/runvil-agent/src/main.rs).
6. **Separate fresh execution from continuation.** Fresh direct runs validate selected routes before execution so setup failures can be recovered safely. Ignore malformed unused routes. [Replay](runvil-agent/crates/agent-host/src/runner/live.rs) restores the archived catalog and roles first. Recorded and stopped work skips live initialization. Freeze credentials once at the first authorized live use, then prepare only the requested model against its [recorded deployment](runvil-agent/crates/agent-host/src/runner/metadata.rs). An unused archived role with a removed key must not block another model. Reject a changed deployment before dispatch. Preserve archive format and prevent automatic retries of a mutating suffix. Retire `CompositeDirectBroker` and `LruPacerPool` after both paths use Core.

## Acceptance tests
- **Routine:** Run the Pro/Flash example through [ordinary](runvil-core/crates-client/harness-client/src/lib-tests.rs) and [journaled](runvil-core/crates/runvil-journal/tests/it/debug.rs) setup. Flash sorts first, yet Pro answers the default call and Flash answers `fast`. Exercise default-role precedence, zero discovery calls, two Hosts sharing a pool, equal model names on different endpoints, and conflicting RunPod deployments.
- **Recovery:** With simulated time, delay a 403 for 150 seconds and check Agent reports the credential failure, original selector and key variable. After a terminal 429 drop the last run, cycle more than 64 quota identities and verify the original key still waits while an independent key can proceed. Test cancellation and permit release.
- **Concurrent change:** Extend the [five-job fixture](runvil-agent/crates/agent-mcp/tests/mcp_server.rs) with default jobs as well as overrides. Force a delayed old read during rotation. Verify the old run finishes with its original key, subsequent runs use the replacement, and failed or canceled refreshes neither publish partial state nor revive removed keys.
- **Replay cutover:** Replay two rounds with an unreadable store and zero live calls. Edit the third round, remove an unused role's key and rotate the needed key. Expect one live request to the original deployment. A changed deployment or early divergence sends zero requests.

## API review and delivery
Use the [library review guide](vibelight/review%20guide.md) before freezing declarations and again on the finished API. Compare today's and proposed APIs on the same routine, recovery and concurrent-change tasks. Count caller decisions and record the first expectation and exact source lookup needed when the declarations fall short.

- **Conceptual vocabulary:** List the distinctions callers need between selector, resolved model, deployment and quota. Keep pool internals private.
- **Discoverability:** Check whether examples distinguish configured models, live discovery, Gateway and offline choices.
- **Information hiding:** Predict default selection, refresh timing, failure recovery and cleanup from public comments alone.
- **Composition:** Trace one configured broker from both stored and programmatic endpoints into ordinary and journaled runs. Count repeated imports, conversions and setup decisions.
- **Locality of change:** Change one role or pacing rule and identify every caller, test and declaration affected.
- **Amortization:** Compare two independent Hosts. Core should settle routing, validation, limits, reuse and cleanup once. Record the strongest reason to retain any existing behavior.

Routing and transport work can proceed in parallel after agreeing on configuration. Integrate both before Agent migration. Pair passing tests and docs with each linear local commit. Run `cargo local-check-all`, `cargo local-test-all`, feature checks, strict lints and docs. Verify locked builds and aligned pins in order: Core, [Web](runvil-plugin-web/Cargo.toml), [Agent](runvil-agent/Cargo.toml).

## Scope
One user, one default configuration. Defer tenant management, new per-prompt selection features, the universal conversation protocol, thinking controls, Gateway development and Brave proxy removal. Confidence: high on the extraction because Agent already implements the routing and Core already owns the transports and shared trait. The highest-risk cases are overlapping refreshes and replay cutover.