---
name: Retire Gateway integration
overview: Remove special Gateway and Workshop handling from Core, Web, Agent and the language guide. Keep native and OpenAI-compatible inference, direct Brave search and replay. Publish through the existing Core and Agent PRs plus two new PRs, then fast-forward the reviewed commits after CI and review settle.
todos:
  - id: core-transport
    content: Check branches, include plan copies in first commits and retire Core Gateway inference and discovery while preserving shared client behavior.
    status: in_progress
  - id: core-identity
    content: Remove special Gateway identity and first-call binding. Verify selection and replay against full model identities.
    status: pending
  - id: core-brave
    content: Remove Gateway credentials and search. Test the explicit Brave resource, pacing and secret handling.
    status: pending
  - id: web-brave
    content: Migrate Web Plugin fixtures, behavior tests and embedded help to Brave.
    status: pending
  - id: agent-direct
    content: Simplify Agent routing, restore, credentials, CLI and MCP. Preserve direct, offline and replay coverage.
    status: pending
  - id: language-docs
    content: Update the language guide and validate the book build and links in parallel.
    status: pending
  - id: publish-pins
    content: Verify sibling builds, publish four PRs in dependency order, align exact revisions and verify locked builds.
    status: pending
  - id: ci-review
    content: Monitor Actions and review replies, resolve findings, propagate changed pins and confirm quiet final heads.
    status: pending
  - id: land-reviewed
    content: Fast-forward upstream to each exact reviewed head, stop on rejection and verify the published commits.
    status: pending
isProject: false
---

# Retire Gateway integration
Keep `InferenceBroker` as the model interface. Anthropic, Gemini, OpenAI Chat Completions and custom compatible servers use the existing direct clients. A released Gateway can be configured as an ordinary compatible endpoint. Workshop breakage is accepted. Leave the standalone products, installer and product manuals untouched.

## Six implementation commits
Check the four working trees, fork tips and upstream bases first. Include the approved plan in each repository’s first commit at `plan/2026-12-25-1-retire-gateway.plan.md`. Pair each change with its tests, help, design notes and public API listings where applicable.

1. **Core: remove Gateway inference and discovery.** Retire `GatewayClient`, [the wire protocol](runvil-core/crates-client/runvil-client/src/gateway_protocol.rs), the discovery feature, platform probes, exports and dedicated tests. Preserve the [transport helpers](runvil-core/crates-client/runvil-client/src/transport.rs), mock server and pacing shared by direct clients. Keep native adapter tests, signed tool turns and the required direct CheapSeek job.
2. **Core: separate identity from transport.** Remove `ModelId::gateway`, `ModelId::GATEWAY` and the [name-only request codec](runvil-core/crates/runvil-types/src/request.rs). Preserve independently used message and reply serialization. Make `Launch.model` display metadata. Remove the [journal’s first-call binding](runvil-core/crates/runvil-journal/src/session.rs) and corresponding Harness hook. Select by endpoint and model through the broker or explicit setup. Test identical names on different endpoints, role precedence, offline replay, lazy continuation and reselection at record zero.
3. **Core: make search Brave-only.** Remove Gateway entries from [provider settings](runvil-core/crates-client/runvil-keys/providers.toml), credential resolution and Harness resources. Use `BaseUrl` and `SecretString` directly. Require explicit Brave identification and a key in the [version 1 resource](runvil-core/crates-client/runvil-client/src/search/resource.rs). Reject old Gateway shapes before sending. Preserve per-key pacing, retries, cancellation, redirects and redaction.
4. **Web Plugin: migrate coverage.** Replace Gateway fixtures with Brave HTTP fixtures in [search tests](runvil-plugin-web/crates/plugin-web/src/web-tests-search.rs). Keep response validation, error mapping, cancellation and unload coverage. Update [embedded search help](runvil-plugin-web/docs/tools/search.md). Preserve `web/fetch` and the Plugin ABI.
5. **Agent: simplify fresh and resumed runs.** Remove Gateway overrides, fallback, discovery, probes and the [direct selection workaround](runvil-agent/crates/agent-host/src/runner/live.rs). Keep [direct routing](runvil-agent/crates/agent-host/src/runner/broker.rs), role-only runs, custom endpoints, offline execution and lazy Brave access. Report actionable provider configuration errors for missing live selections. Reject incompatible archived routes instead of silently rerouting. Update CLI, MCP, credential UI, trace naming, diagnostics and help. Preserve exit code 3 and test secret redaction, tool use and replay against direct mocks.
6. **Docs: describe the shipped paths.** Update [the introduction](runvil-docs/src/introduction.md) and [language guide](runvil-docs/src/language), including model IDs, search behavior, configuration and errors. Replace Workshop-specific assumptions with Host behavior. Run the [guide builder](runvil/guide/build.py) tests, books-only build and link checks.

## Verify and publish
- Develop against sibling checkouts with [Agent’s local workflows](runvil-agent/CONTRIBUTING.md). Run `cargo local-check-all` and `cargo local-test-all`. Run repository formatting, locked tests, strict lint, rustdoc and structural checks, Core facade checks, Web release and dependency checks, and Agent CLI/MCP smoke tests. Draft and validate docs in parallel.
- Reuse [Core PR #141](https://github.com/cppalliance/runvil-core/pull/141) and [Agent PR #33](https://github.com/cppalliance/runvil-agent/pull/33) on `develop`. Open Web from fork `master`. Open Docs from standard `develop` based on upstream `master`: the two docs masters have identical trees but divergent histories. Refresh each PR description from its complete base diff, preserving prior work.
- Publish Core first. Pin [Web](runvil-plugin-web/Cargo.toml) to that exact review head, then pin [Agent](runvil-agent/Cargo.toml) to both heads. Regenerate both lockfiles. Verify clean locked builds without local patches and a single Core revision. Propagate any later dependency fixes downstream and rerun affected gates. If a pin cannot be fetched before landing, stop and report it before advancing upstream.

## Review and land
Monitor latest-head GitHub Actions and review replies together. Fix failures, address or explain feedback, push focused follow-ups and recheck affected PRs. Require green checks, satisfied review requirements, resolved actionable threads and two unchanged polls a minute apart after reviews finish. For Markdown-only Docs, use local validation plus any configured CI and skip waiting on CodeRabbit.

Recheck actual branch rules, review heads and fast-forward ancestry before each push. Both existing PRs currently show `BLOCKED` despite successful checks and zero unresolved threads. Respect any outstanding requirement. Fast-forward Core, Web, Agent, then Docs with `git push upstream <reviewed-sha>:refs/heads/<base>`. Stop on rejection or changed tips. Verify each upstream SHA and report PR links, checks and any remaining blockers.

Confidence: high. The direct paths already exist, and the manifests establish the Core to Web to Agent publication order.