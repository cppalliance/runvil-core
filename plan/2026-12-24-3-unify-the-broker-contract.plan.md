---
name: Unify the broker contract
overview: Let every workspace caller pass a configured client directly to the Harness. Unify the broker contract, make live targets explicit and remove the unused Pack decoration hook while preserving replay.
todos:
  - id: caller-baseline
    content: Establish the live, replay and edited-fork baselines using actual workspace callers.
    status: completed
  - id: explicit-services
    content: Replace IntoShared with explicit Arc arguments, including the journal recorder and Agent timer. Test handle identity.
    status: in_progress
  - id: one-contract
    content: Re-export the shared InferenceBroker and OfflineBroker and prove configured clients work through the public API.
    status: pending
  - id: direct-clients
    content: Migrate fresh and pinned Agent routes before retiring the forwarding wrappers and alias.
    status: pending
  - id: live-target
    content: Replace the two optional preparation arguments with LiveTarget and verify deferred activation.
    status: pending
  - id: pack-wrapper
    content: Remove PackWrapper independently while preserving registration, isolation and lifetime assertions.
    status: pending
  - id: caller-verification
    content: Review the resulting interface from the caller's perspective and verify local and pinned builds in dependency order.
    status: pending
isProject: false
---

# Unify the broker contract

## Caller contract
A Host configures a client once and shares it across runs. The Harness owns effect dispatch and replay. A caller should be able to write:

```rust
let broker = Arc::new(DirectClient::from_endpoint(endpoint, model)?);
let setup = RunSetup::new(recorder, broker.clone(), timer);
```

The current client and Harness traits have identical methods but distinct Rust identities. Make the constructor take the three handles [RunSetup](runvil-core/crates-harness/harness-runner/src/harness.rs) already stores:

```rust
pub fn new(
    recorder: Arc<dyn RunRecorder>,
    broker: Arc<dyn InferenceBroker>,
    timer: Arc<dyn Timer>,
) -> Self;
```

**Scope and tradeoff:** The workspace contains all callers. Update them in place and document the resulting API. Explicit ownership costs `Arc::new` at one-shot call sites. Of 57 calls at review time, 54 are tests and one is an [example](runvil-core/crates-harness/runvil/examples/run-prompt.rs). Both production callers already share the broker. [Session::setup](runvil-core/crates/runvil-journal/src/session.rs) wraps `JournalRecorder`; [Agent](runvil-agent/crates/agent-host/src/runner.rs) wraps `TokioTimer`.

## Replay boundary to preserve
- [RunHistory](runvil-core/crates-harness/harness-runner/src/history.rs) supplies the saved catalog, role bindings and typed answers. The [Driver](runvil-core/crates-harness/harness-runner/src/effect_loop.rs) handles recorded answers and stops before preparing live services. Keep the journal independent of broker implementation and the existing archive format intact.
- Agent's [Services](runvil-agent/crates/agent-host/src/runner/live.rs) currently implements both interfaces. Trace why `models()` always returns an error and `chat()` depends on prior preparation. Verify the Driver restores the catalog first and only asks for live credentials after the recorded prefix drains. Judge the design by those guarantees, not by the number of wrappers removed.

The Driver prepares exactly one live operation at a time per call. Express this in [LiveServices](runvil-core/crates-harness/harness-runner/src/history.rs) rather than requiring each implementation to check two optional arguments:

```rust
pub enum LiveTarget<'a> { Model(&'a ModelId), Tool(&'a ToolId) }

fn prepare<'a>(&'a self, target: LiveTarget<'a>) -> BoxFuture<'a, Result<(), Error>>;
```

## Implementation and commit order
Establish the behavior below first. Write tests before implementation and commit each passing change with its tests, relevant docs and API listing. Keep commits local and linear.

1. **Make ownership explicit.** In [harness.rs](runvil-core/crates-harness/harness-runner/src/harness.rs), remove `IntoShared`, its nine implementations and the conversions in `RunSetup::new`. Migrate bare arguments, example and re-exports. Keep pointer-identity tests for concrete and erased Arcs; use `handle.clone()` where coercion requires it. This removes the reproduced Rust E0119 overlap before trait unification. Preserve `.history(...)` and `.live_services(...)` on their existing paths.
2. **Keep one trait.** Use [runvil-types](runvil-core/crates/runvil-types/src/broker.rs) as the definition of `InferenceBroker` and `OfflineBroker`. Replace both copies in [performers.rs](runvil-core/crates-harness/harness-runner/src/performers.rs) with re-exports through the existing Harness paths. Preserve `models`, `supports_streaming`, `chat`, `Timer` and the offline behavior. Keep the Harness independent of HTTP client crates.
3. **Prove interoperability before deletion.** In [client tests](runvil-core/crates-client/harness-client/src/lib-tests.rs), pass configured direct and Gateway clients through the public Harness API. Prove a broker implementing only the shared trait also works in `Session::setup` using [journal tests](runvil-core/crates/runvil-journal/tests/it/debug.rs).
4. **Migrate Agent first.** In [routing](runvil-agent/crates/agent-host/src/runner/broker.rs), store the paced `DirectClient` in `DirectEntry` via `BuiltDirectClient::into_entry` for fresh and pinned routes. Pass the configured `GatewayClient` directly and delete `ConfiguredGatewayBroker`. Keep `CompositeDirectBroker`, exact model lookup, deployment validation, rejection of ambiguous RunPod deployments, diagnostics, limits and pacing.
5. **Retire the adapters.** Once callers use the clients directly, remove `DirectBroker` and `GatewayBroker` from [harness-client](runvil-core/crates-client/harness-client/src/lib.rs) and the alias from [transport.rs](runvil-core/crates-client/runvil-client/src/transport.rs) and [client exports](runvil-core/crates-client/runvil-client/src/lib.rs). Keep timer and resource helpers. Check the workspace for stale imports and constructor calls.
6. **Type live preparation.** Introduce `LiveTarget`, update the facade, dispatch, Agent and all test implementations together. Keep synchronous `prepare_render` separate. Verify lazy preparation, closed routes, cancellation and the recorded catalog guard.
7. **Remove `PackWrapper` in its own commit.** Its sole caller is a [lifecycle test](runvil-core/crates-harness/harness-runner/tests/it/plugins.rs) that records names and returns each Pack unchanged. Remove the alias, field, setter, exports and [creation plumbing](runvil-core/crates-harness/harness-runner/src/packs.rs). Update [Host docs](runvil-core/crates-harness/harness-runner/src/host.rs) and [registration diagnostics](runvil-core/crates-harness/harness-runner/src/plugins.rs). Keep the guard against bypassing scoped creation and assert Pack identity, isolation and teardown directly in the fixture.

## Prove the same tasks before and after
- **Routine:** Run a direct model, a configured keyless Gateway and an offline prompt. Verify model selection, limits, callback order, cancellation and the empty offline catalog. Use local mocks.
- **Recovery:** Run [archived startup](runvil-core/crates/runvil-journal/tests/it/resume.rs), [dispatch ordering](runvil-core/crates-harness/harness-runner/src/effect_loop-tests.rs) and [Agent replay](runvil-agent/crates/runvil-agent/tests/it/journal_and_inspect.rs) tests. Assert zero credential reads, live catalog calls or inference requests for recorded work. Keep recorded model failures distinct from history or recorder refusal.
- **Cutover:** Extend the [edited fork](runvil-core/crates/runvil-journal/tests/it/debug.rs) scenario through an Agent direct-provider mock. Replay two rounds, change the third and rotate the credential. Expect exactly one live request with the new key to the original deployment. Changing that deployment or diverging before cutoff must fail before any request.
- **Changed requirement:** Share one configured client across two Hosts. Verify the same allocation, independent callbacks and cancellation, and preserved request limits.

## Final review and delivery
Apply the [library review guide](vibelight/review%20guide.md) to the public declarations and examples first. Repeat the three caller tasks. Record any source lookup still needed, who owns the underlying decision and whether the new interface saves enough caller work to justify the change. A workspace broker should implement one trait and work with ordinary and journaled runs.

Check [facade exports](runvil-core/crates-harness/runvil/src/lib.rs), [API listing](runvil-core/crates-harness/runvil/public-api.txt), rustdoc, [Core overview](runvil-core/README.md), [client guidance](runvil-core/crates-client/harness-client/AGENTS.md) and the [Harness](runvil-core/decisions/harness-and-host.md) and [model](runvil-core/decisions/models-and-conversations.md) decisions. Show direct configuration and both layers of `Harness::run` errors.

Use sibling overrides for coordinated edits. Run independent mock suites in parallel, then `cargo local-check-all` and `cargo local-test-all` from Agent. Verify feature configurations, strict lints, examples and docs. Finalize pins in order: Core, [Web](runvil-plugin-web/Cargo.toml), [Agent](runvil-agent/Cargo.toml). Refresh lockfiles, confirm a single Core revision and verify ordinary locked builds before committing each consumer.

The process-owned broker, streaming API review and universal conversation format remain separate. Confidence: high on this scope because all callers can migrate together and replay already belongs to the Driver.