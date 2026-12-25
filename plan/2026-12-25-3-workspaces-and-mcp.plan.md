---
name: Optional workspaces and the MCP client
overview: Give Agent one PluginSet, a default Host and a Host for each open workspace. Load credentials once, prepare real MCP tools per run and keep the existing client available during rollout.
todos:
  - id: contracts
    content: Pin the caller examples, registration rules, credential boundary and recovery cases in tests.
    status: completed
  - id: plugin-api
    content: Coordinate load, attachment and cancellable catalog preparation across the C contract, SDK, loader and shipped Plugins.
    status: completed
  - id: application
    content: Build one trusted PluginSet and default Host. Support file and inline runs without a workspace.
    status: completed
  - id: workspaces
    content: Open and query a directory, bind its Host, enforce file and Pack policy, and expose check, run and close through Agent.
    status: completed
  - id: roles
    content: Bind roles once per run and test transitive minimum context requirements before any Lua executes.
    status: completed
  - id: client
    content: Build the separate MCP Plugin with HTTP, stdio, shared connections, frozen catalogs and a native Lua prelude.
    status: completed
  - id: replay
    content: Restore the catalog without discovery and check current authorization before live work.
    status: completed
  - id: documentation
    content: Ship the model-facing workflow through discovery, live help and the Runvil guide. Execute the published examples as contract tests.
    status: completed
  - id: rollout
    content: Compare both clients, verify all consumers and switch the registration only after the acceptance tests pass.
    status: in_progress
isProject: false
---

# Optional workspaces and the MCP client

**A caller can run a prompt without opening anything first.** Runvil Agent owns one `PluginSet` and a default `Host`. Opening a workspace adds a `Host` with its own prompt names and policy. Every execution gets a new `Harness`, even when two executions use the same prompt at the same time.

**Roles stay fixed for the run.** A child called through `execute` inherits every role binding. Its context requirement applies all the way up to the entry prompt. [Section 6](#6-bind-roles-once-per-run-and-propagate-context-requirements-upward) shows why Core already enforces this.

### Local implementation and rollout

The implementation spans `runvil-core`, `runvil-agent`, `runvil-plugin-api`, the new [MCP client](../../runvil-plugin-mcp/README.md), the SDK consumers, [Runvil Docs](../../runvil-docs/src/language/18-workspaces.md) and the [site](../../runvil/guide/build.py). Links assume sibling checkouts. The acceptance cases below describe the rollout criteria. The evidence here distinguishes exercised cases from remaining release checks.

| Area | Verified locally |
|---|---|
| Contract | 0.13 SDK and generated C header, layout checks, static Plugins, credential-bearing load, independent attachments, synchronous wake before pending, refusal and cleanup. See [the SDK fixture](../../runvil-plugin-api/crates/runvil-plugin-sdk/src/testing/preparation.rs). |
| Workspace | [The HTTP test](../../runvil-agent/crates/agent-mcp/tests/mcp_server.rs) reads the live guide, writes its examples and exercises session ownership, immutable prompt sources, checking, executing, closing and independent inline input. [CLI tests](../../runvil-agent/crates/runvil-agent/tests/it/check_and_run.rs) exercise the separate workdir and read/write grants. |
| Client | [Local transport fixtures](../../runvil-plugin-mcp/tests/transports.py) call two servers with the same tool name over stdio and Streamable HTTP, through the linked client and the exported library. They promote one tool and a namespace, check access denial and replay with both servers gone and a malformed credential file. A loopback model fixture checks the exact static schemas, calls a promoted tool, discovers and calls the remaining dynamic tool and replays all four rounds offline. [Unit tests](../../runvil-plugin-mcp/crates/plugin-mcp-client/src/tests.rs) cover names, forged routes, empty allowlists, deferred startup and duplicate destinations. |
| Compatibility | Core's existing [Rust client](../crates/plugin-mcp/src/lib.rs) remains available to its embedders. Agent had no linked MCP implementation. Its new registration is independent. No run loads both implementations under the same Pack name. |
| Documentation | The live topic, model card, MCP resource, CLI guide, numbered language chapter and site Pack reference all describe the same workflow. |

**Verification on Windows.** The nine-workspace test matrix reported 5,604 passes, 26 ignored and no failures. Core's separate all-features nextest run passed 4,100 tests with 26 skipped. The counts overlap. The local build and Clippy matrix, SDK 1.85 check, C and C++ layout tests, Core public API check, strict rustdoc, Core custom lints and offline dependency checks for Agent and Web passed. All four Python transport tests and the six site-builder tests passed. The full site build produced the language chapter, CLI chapter, MCP Pack reference and Rust reference. No external model or server was used for the MCP fixtures.

**Release boundary.** Current manifests and lockfiles select local sibling paths for unpublished changes. The new checkout still needs a published repository. Pin the SDK, then Core and the dependent Plugins, then Agent to reviewed revisions and repeat clean isolated builds. Once the remote is available, set the site repository variable `RUNVIL_MCP_PUBLISHED=true` to include its Pack reference in CI. Local builds discover the sibling automatically. Before retiring the old client, run a shared comparison fixture for disconnects, content conversion and error paths, exercise process-tree cleanup on Unix and Windows, and test stalls and cancellation under load. Keep the old registration available to embedders until then.

## 1. Start with the caller

Following the [Vibelight review guide](../../vibelight/review%20guide.md), the responsibility of `agent-host` is to turn a caller's choice of prompt and inputs into a run with the right sources, permissions, models and tools. CLI and MCP callers should never assemble a `Host`, read a keyring, build a role map for linked prompts or manage a Plugin lifetime.

### Run one prompt

```sh
runvil review.md --workdir ./project
runvil - --offline < hello.md
```

The equivalent `runvil_run` arguments for a self-contained prompt fit in one request. The source is a complete Runvil document.

```json
{
  "source": "---\nrunvil: 0\nname: hello\ndescription: Return a greeting\n---\n\n## Run\n\n```lua\nreturn 'hello'\n```\n",
  "offline": true
}
```

No workspace, TOML lookup, prompt directory or real filesystem mount is needed for this request. The live default Host makes every application-approved Pack and configured MCP server available under normal offer rules. This never puts every tool in the model's Static Set automatically.

### Reuse a collection, recover from an error, change the target

A client opens `reviews` and keeps the returned `workspace` ID. It can query properties and prompt names again without reopening the directory. It then runs `review.md` against two different projects and closes the collection. `ws_1` stands for the actual ID in every subsequent call.

| Tool | Arguments | Result |
|---|---|---|
| `runvil_open` | `{"directory":"/prompts/reviews"}` | `{"workspace":"ws_1","prompts":["review.md","summarize.md"]}` |
| `runvil_get_workspace` | `{"workspace":"ws_1"}` | Directory, configuration, prompt names, role defaults, enabled Plugins and Packs, permitted server names and file rules |
| `runvil_check` | `{"workspace":"ws_1","prompt":"reviw.md"}` | Unknown prompt in this workspace. List the available names in the diagnostic. |
| `runvil_run` | `{"workspace":"ws_1","prompt":"review.md","workdir":"/projects/a"}` | Existing result or job ID |
| `runvil_run` | `{"workspace":"ws_1","prompt":"review.md","workdir":"/projects/b"}` | Independent result or job ID |
| `runvil_close` | `{"workspace":"ws_1"}` | `{"closed":true}`. Admitted jobs keep running. |

The typo fails before any execution. Correcting it needs no new workspace. To try a different model for one run, supply a role override on that request. To change workspace defaults, edit the configuration and open the directory again. A failed open publishes nothing and leaves the old handle usable. Close the old handle after the new one succeeds. Never retry a dispatched tool or rerun a prompt automatically after an ambiguous failure.

### What the public API leaves unclear today

| Question and first expectation | Evidence from the current caller | Decision |
|---|---|---|
| Does a file run need a workspace to find a second prompt? Initially it looked like one file was the limit. | [AgentPromptFinder](../../runvil-agent/crates/agent-host/src/prompts.rs) searches siblings and include directories. An [Agent test](../../runvil-agent/crates/agent-host/src/runner.rs) executes `worker.md` from a second directory. | Preserve this behavior. Opening a workspace adds a reusable, bounded set of names. |
| Does the application already have one set? Sharing loaded Plugins suggested yes. | [PluginSets](../../runvil-agent/crates/agent-host/src/runner/plugin_sets.rs) caches loads and selections separately. Help has a separate selection, and an unscoped request attaches a new Host. | Make one set an Agent ownership rule. Core can still embed independent applications. |
| Can a workspace hide a tool by omitting `uses:`? That would be convenient. | [Pack preparation](../crates-harness/harness-runner/src/packs.rs) includes undeclared Packs. Lua can call a catalog tool without offering it. | Filter before parsing and catalog creation. `uses:` declares requirements and installs preludes. |
| Does the Rust `ready` hook already let a library Plugin discover tools? The trait suggests it does. | The [SDK dispatcher](../../runvil-plugin-api/crates/runvil-plugin-sdk/src/entry/pack.rs) calls `tools()` inside `RV_PACK_NEW`. The [loader](../crates-harness/harness-plugin-loader/src/pack.rs) caches the result before the Harness awaits readiness. | Let the SDK complete discovery before returning the execution catalog. |
| Must promotion move an entry between two mutable lists? | [SectionVm](../crates-engine/runvil-lua/src/vm.rs) removes static IDs from dynamic expansion in [either offer order](../crates-engine/runvil-lua/src/tools/tests-render.rs). | Resolve names in the Plugin and reuse `tools.offer`. |

### Implementation review

- **Routine use.** A caller supplies an entry and inputs. Keep installation, credentials, indexing, graph checks and role precedence inside Agent. Keep session IDs out of Rust execution and the Engine. A queued job must retain the selected workspace even after close.
- **Recovery.** An invalid TOML file or a refused attachment must leave every existing handle usable. A disconnected server cannot trigger resubmission of a tool call. A check, help request or playback must have a path that does no discovery.
- **Changing policy.** Removing a Plugin from a workspace must also remove undeclared tools. Filter the accepted registrations before attachment, preserving the association with each actual load. Never hand the disabled Plugin a run.
- **Cost of migration.** Existing static Plugins, SDK tests and direct loader callers read tools immediately after creation. Keep that operation synchronous for them. Only a dynamic Pack enters preparation. Reuse Pack deletion to cancel a pending instance. Keep default load and attachment methods for Plugins that ignore configuration. A changed C layout still requires a coordinated rebuild.
- **Build boundary.** The repositories pin Git revisions. Use sibling builds for unpublished changes and verify the selected sources. A release needs published revisions before a reproducible pinned build is possible. Do not invent revision IDs or switch the existing Rust client out from under its callers.

## 2. Who owns what

| Lifetime | Owns | Ends when |
|---|---|---|
| Agent application | One immutable credential snapshot, one `Arc<PluginSet>`, one default `Arc<Host>`, broker pool and journal guards | Shutdown drains jobs and releases Hosts, then unloads Plugins |
| Loaded Plugin | Shared services. MCP owns its runtime, server connections, child processes and latest complete listings | The final dependent handle drops |
| Host | One prompt finder, enabled Pack view and one attachment per participating Plugin. MCP holds the permitted server names here | The default Host lasts for the application. A workspace Host lasts through the last admitted job |
| Run | Parsed prompt graph, selected models, VFS, recorder, controls, one `PluginRun` per participating Plugin and one instance of each usable Pack | Execution and its outstanding callbacks finish |
| Section entry | Lua VM, `mcp` userdata, offers and the two sets frozen at the first `models.loop` round | The section exits |

Keep `PluginHost`. A workspace-specific list of MCP servers gives it a concrete job. A single mutable Host would require changing the finder and permissions under concurrent callers. Loading the Plugins again for each workspace would duplicate processes and connections. The [existing attachment and execution handles](../crates-harness/harness-plugin-loader/src/scope.rs) already provide the middle lifetime.

Only Agent knows what a workspace directory, TOML file, MCP session or workspace ID means. Core accepts a finder, a selection of Plugins, settings and a run setup. The Engine receives resolved data. It never opens a directory, reads credentials or connects to a server.

## 3. Agent's Rust API

The launcher selects the credential source, installation options and startup mode once. [SharedRuntime::start](../../runvil-agent/crates/agent-host/src/runner/workspace.rs) consumes the unstarted handle. Clone the returned handle for subsequent jobs.

```rust
use agent_host::{ModelOptions, PluginOptions, RunRequest, SharedRuntime, Startup};

let app = SharedRuntime::new()
    .with_run_credentials(false, None)
    .start(PluginOptions::default(), ModelOptions::default(), Startup::Live)
    .await?;

let single = app.execute(RunRequest::file("review.md")).await?;
let inline = app.execute(RunRequest::source(markdown)).await?;

let reviews = app.open_workspace("reviews").await?;
let names = &reviews.info().prompts;
let mut request = reviews.prompt("review.md");
request.workdir = Some("project".into());
let outcome = app.execute(request).await?;
```

- `Startup::Live` freezes the store, environment and MCP configuration for a fresh application. `Offline` skips credentials and external startup. `Continuation` loads credentials once after replay preflight and defers connections until live work needs them.
- `RunRequest::file`, `RunRequest::source` and `Workspace::prompt` set up each routine entry without requiring the caller to coordinate fields. Existing struct-literal callers keep `prompt`, execution options, check, journal and model overrides. `Origin` distinguishes a file, complete source, CLI directory or retained workspace. A replay with no replacement uses the archived graph and the selected workspace's policy. The source's diagnostic name is `inline.md`. The debug representation omits its text.
- `Workspace` owns the Finder, Host, immutable settings and application identity through a shared handle. `info()` returns a borrowed `WorkspaceInfo` with `directory`, `config`, `prompts`, `models`, `plugins`, `packs`, `servers()` and `files`. A prompt request holds a clone. The last clone releases the Host. A handle from a different application is rejected.
- An invalid directory, rejected attachment or invalid configuration fails the open before publication. Correct the files and reopen. Existing handles keep their snapshot. Checking a listed name validates its graph. Executing a missing name reports the permitted names. Loading a replacement credential document requires restarting the application.
- `execute_shared` retains explicit progress and cancellation for detached jobs. `HostFailure`, `Diagnostic` and `RunOutcome` preserve the existing execution contract. Legacy unstarted embedders can continue using the low-level Host scope and Plugin cache. Production CLI and daemon runs use the started application. A started runtime always uses its approved installation and credential snapshot.

## 4. Opening a workspace

```text
reviews/
    runvil.toml
    review.md
    summarize.md
```

```toml
[plugins]
enable = ["std", "web", "mcp"]

[mcp]
servers = ["github", "linear"]

[models]
default = "local/general"
strong = "local/reasoning"

[files]
read = ["src", "docs"]
write = ["reports"]
```

The example assumes an application endpoint named `local`. The following rules govern an open.

1. **Open explicitly.** `runvil --workspace ./reviews review.md --workdir ./project` opens the directory for that CLI invocation. `runvil_open` takes an explicit directory. No parent walk, automatic opening, change to the process working directory or per-session “current workspace”. A directory alone works. Missing `runvil.toml` means inherited settings, while an unreadable or invalid file fails the open.
2. **Index the collection.** Accept regular UTF-8 `.md` files directly in the directory. Require at least one. Use exact filenames including the extension. Reject ambiguous case aliases, links escaping the root and non-local names. Read at most 1,024 files including the manifest, 16 MiB in total, on a blocking worker. Use [`AgentPromptFinder::archived`](../../runvil-agent/crates/agent-host/src/prompts.rs) over the snapshot. Keep the file map for diagnostics. `insert_dir` rereads files on every lookup, which would mix revisions in an open collection. Reopening picks up added, changed and deleted files.
3. **Validate the manifest.** Reject unknown fields, duplicate entries, unknown roles, selectors with invalid syntax, unavailable Plugin names and unauthorized server names. Parse TOML only in `agent-host`. Report the path and field without echoing arbitrary values. Reject secrets, endpoint definitions, executable paths and Plugin library locations here.
4. **Attach and publish.** Build the Host with the exact selection and finder. Publish its handle only after validation and requested attachments succeed. Work on disk and foreign callbacks stay outside registry locks. An open lists candidates. Check or run parses only the chosen entry's reachable graph. One malformed unrelated prompt therefore cannot prevent the other prompts from running.
5. **Resolve by name.** A workspace entry uses the snapshot finder and the exact indexed name. A sibling is callable only through the calling prompt's own `prompts:` list and `execute`. Preserve recursive parsing, permitted cycles, and existing runtime depth limits. A → B → C allows B to execute C. A must explicitly list C to execute it directly. A missing link fails before the first step. No global include fallback for an opened collection.

### Query the open workspace

Add one read-only tool, `runvil_get_workspace`. Its only argument is the `workspace` ID returned by `runvil_open`, for example `{"workspace":"ws_1"}`. Return the same ID and the following public properties for the example above.

```json
{
  "workspace": "ws_1",
  "directory": "/prompts/reviews",
  "config": "runvil.toml",
  "prompts": ["review.md", "summarize.md"],
  "models": {"default": "local/general", "strong": "local/reasoning"},
  "plugins": ["mcp", "std", "web"],
  "packs": ["runvil/mcp", "runvil/std", "runvil/subagents", "runvil/user", "runvil/web"],
  "mcp": {"servers": ["github", "linear"]},
  "files": {"read": ["docs", "src"], "write": ["reports"]}
}
```

- `runvil_open` returns `workspace` and `prompts` from this same snapshot. `prompts` is the complete sorted list of legal entry names, including helpers. A name's presence says it is indexed. Use `runvil_check` to validate its graph and input. Bound the index at open so the full response fits both MCP response formats. Never silently truncate it.
- Return the directory the caller opened, `config: null` when no manifest exists, and stable sorted names. `models` contains the merged explicit application and workspace defaults before request overrides and fallback. `files: null` means inherited application policy. File rules describe virtual paths. No workdir is bound until a run. Listed Packs are selected installations. Availability can still depend on the run, for example `user` requires a user.
- Build this projection from the same validated state used for execution. Never serialize the Host, raw TOML, prompt source, keys, endpoints, headers, launch arguments or private configuration. Querying never reloads the workspace, attaches another Host, discovers tools or starts a job. Apply the same session lookup and closed-handle error to get, check, run and close.

### Keep three directories independent

| Location | Meaning |
|---|---|
| Workspace directory | Configuration and prompt source only |
| `workdir` | Per-run directory mounted at `/` for tools, subject to policy. With no workdir use the existing isolated memory VFS. |
| Application configuration directory | Administrator or user choices about credentials, installed Plugins and server definitions |

Compile `[files]` once into rules for [`VfsRef::builder().policy(...)`](../crates-engine/runvil-vfs/src/router.rs). Interpret paths as component prefixes under the run's virtual root. A write grant includes reading the target. With a `[files]` table, omitted lists grant nothing. Without it the application's current policy applies. Intersect grants with application and request limits. Reject absolute paths, traversal, drive and device names.

A path check alone cannot filter a parent directory's contents. For restricted disk access, mount each disjoint grant with [`RealBackend::rooted`](../crates-engine/runvil-vfs/src/real.rs) at its matching virtual prefix and keep the rest off disk. Use read-only backends for read grants. Give overlapping paths the union of their permissions within the application ceiling. Check link containment on use, both sides of a move or copy, listings and globs. Refuse operations that cannot be confined. Test a link from `src` to a forbidden sibling and a rename from `reports` into `docs`.

Prompt lookup, journal files, traces, exports and explicit output paths are separate Agent operations subject to the application's path policy. An MCP server and a native library can access resources outside the VFS. Operators must approve them independently. A collection supplied by an untrusted caller cannot confer new machine permissions.

### CLI and MCP adapters

- **File.** Preserve `Host::parse_with` and search order of entry directory, explicit includes and `RUNVIL_INCLUDE_DIRS`. A sibling TOML file has no effect. The CLI keeps its path semantics and MCP keeps resolving relative input paths against `workdir` when supplied.
- **Source.** `runvil -` reads UTF-8 prompt source from stdin. Reject simultaneous `--input-file -`. MCP accepts `source` on run and check. Use the stable name `inline.md` with a single-entry snapshot. Reject explicit include directories for inline input. Use a standalone file with include directories or open a workspace for linked sources. Never scan an incidental directory or create a temporary prompt. Use a neutral job label. An explicit journal can contain the source, just as for files.
- **Named.** Require a valid workspace handle plus an indexed name. Reject `source`, path traversal, external include directories and per-request Plugin loading. Describe the valid combinations in each flat schema. Reject conflicting or missing entries in one shared handler validator. Use the same selection for check, run and edited replay. Allow a workspace with an archived replay and no replacement name.
- **Lifetime.** Bind opaque IDs to the initiating [MCP session](../../runvil-agent/crates/agent-mcp/src/protocol.rs). Carry session identity through [ordinary and streaming requests](../../runvil-agent/crates/agent-mcp/src/server.rs) and the [stdio bridge](../../runvil-agent/crates/agent-mcp/src/bridge.rs). Require a live session only for workspace operations. The ID selects a collection within an authorized session. It grants no new privileges. Keep a bounded registry, expire abandoned sessions and release their handles on delete or shutdown.
- **Race with close.** Clone the handle under the session lock before [queueing a job](../../runvil-agent/crates/agent-mcp/src/jobs.rs). Close removes the entry under that same lock. Earlier jobs, including queued jobs, finish normally. Later requests, foreign IDs and repeated closes return an unknown-workspace error. Never fall back to the default Host. Release the lock before dropping a Host or awaiting any work. Keep inspection and cancellation by job ID.

**Acceptance test.** Open two directories containing `review.md` with different helpers and policies. Queue a job on A, close A before its worker starts and run B concurrently. Verify their exact outputs and allowed files. A new job on A fails. A simultaneous standalone file and an inline run see neither collection. Edit a helper and reopen B. Only the new handle sees the edit.

## 5. Load once and attach many times

### Establish trust before loading

[Agent discovery](../../runvil-agent/crates/agent-host/src/plugins.rs) formerly considered libraries beside a prompt. [Help](../../runvil-agent/crates/agent-host/src/runner.rs) could search the current directory and MCP check allowed per-request Plugin directories. A Plugin receives the application credential document, so these paths now use the trusted installation policy.

1. Resolve installation policy from application startup options. Only linked Plugins and explicitly trusted installations may load. Resolve and approve library locations before opening a library, including anything in a search tier that might later be shadowed. Deduplicate canonical paths and linked entries. Keep ordered precedence and duplicate diagnostics. An approval check after calling foreign code is too late.
2. Resolve the startup credential policy once using [`KeyStore`](../crates-client/runvil-keys/src/store.rs). Build the typed broker inputs and the JSON document from the same snapshot. Include the resolved provider entries, existing `runvil/web-search` object and `mcpServers` map. Read the latter from an application-owned `mcp.json` selected at startup, defaulting to `~/.runvil/mcp.json`. Missing default means no servers. A missing explicit file, duplicate key or malformed document fails startup. The Plugin handles individual bad server entries. Keep storage formats and key lookup in `runvil-keys`.
3. Supply the document before any Plugin loads. Use the [existing builder](../crates-harness/harness-runner/src/plugins.rs) for linked entries and approved paths. Check reports once, retain safe diagnostics and fail the application start on an unaccepted installation. Construct the default Host from the approved set and an empty default finder. Detach and unload partial successes on failure.
4. Remove automatic directory loading at run, check, help and workspace open. Move CLI Plugin flags to startup. Reject MCP per-request Plugin paths and credential source changes. An explicit `no_keyring` conflicting with daemon policy must fail before a job starts. Configure the daemon at launch. Changing keys or the server list requires restarting it. An interactive CLI credential repair can retry startup before publication, never mutate a live set.

A workspace may select installed Plugins by name only. Native Plugin discovery from workspace directories is out of scope. Ignore libraries in the root and any `plugins/` folder. The full credential document is available to **every trusted Plugin**. The policy controls what prompts can call. It cannot confine malicious native code in the same process.

### Core and SDK declarations

```rust
// Core, re-exported through runvil
impl PluginSetBuilder {
    pub fn with_credentials(self, document: serde_json::Map<String, Value>) -> Self;
}

impl HostBuilder {
    /// Attach exactly these Plugin names with their own public settings.
    /// Empty selects no optional Plugins. Unknown names and refusals fail the build.
    pub fn build_selected(self, settings: &BTreeMap<String, Value>)
        -> Result<Arc<Host>, Error>;
}

// runvil-plugin-sdk, changed methods of Plugin
fn load_with(credentials: &str) -> Result<Self, Refusal> { Self::load() }
fn attach_with(&self, settings: &str)
    -> Result<Option<Box<dyn PluginHost>>, Refusal>;
```

`PluginSetBuilder` stores the document behind a private redacted owner, serializes it once and moves that owner into the set. Omission means `{}`. Apply it to every queued load independent of builder call order. Agent queues entries and paths directly. Reject `with_loaded_plugin` mixed with an explicit credential document before installation. The credentials of a previously loaded instance cannot be replaced. Preserve empty-document standalone loaders and the Rust installer path for existing consumers.

`load_with` lends JSON text for the load call. `attach_with` lends only that Plugin's nonsecret JSON object for the attachment. Append `credentials: RvStr` to `RvLoadArgs` and `settings: RvStr` to `RvAttachArgs`. The loader owns the bytes through return. Plugins retain only parsed values they need. Neither value appears in debug output. Keep the stateless default for `attach_host` and the existing `PluginHost::begin_run` and `PluginRun::new_pack` signatures.

Move [Web](../../runvil-plugin-web/crates/plugin-web/src/web.rs) parsing of the Brave resource to load. Keep search unavailable when credentials are absent. Keep `web/fetch` usable. Retire Agent's per-call secret readers and [`provide_web_search`](../crates-client/harness-client/src/lib.rs) from this path. Existing `HostResources` can carry nonsecret run limits. A call cannot replace a loaded credential, endpoint or server definition. Keep credential-bearing options for legacy embedders. Started applications accept only per-run routing overrides and nonsecret limits. Register resolved secrets with the redactor before diagnostics. Never put the document, environment values, headers, commands with arguments or private URLs in a journal, trace, refusal or help output. The [SDK load handler](../../runvil-plugin-api/crates/runvil-plugin-sdk/src/entry/plugin.rs) currently forwards panic text. Replace it with a fixed diagnostic for credential-bearing calls and cover refusal logs as well as returned errors.

### Apply the selection once

`HostBuilder::build()` keeps the all-installed default. For a workspace, Agent translates `[plugins].enable` into Plugin names and their settings. Omission inherits the application selection. `[]` enables only Harness built-ins. Each Plugin supplies all its winning Packs. `mcp` receives `{"servers":["github","linear"]}` in this example. Omission inherits authorized servers, `[]` selects none. Settings for a disabled Plugin fail validation. The MCP attachment validates exact namespace names without waiting for a connection.

Keep original Plugin slots. Bind a filtered view over the same registry and attach once per selected Plugin. Use that view for `Host::packs`, `Host::help`, declaration checks, run creation, extra Packs, Lua lookup, dispatch and the recorded roster. Keep `PluginSet::help` for application documentation. A disabled Pack must be unreachable through `tools.call`, `tools.packs.extras()`, generic discovery and forged tool IDs. The Harness always supplies `user` and `subagents` under their existing rules.

**Acceptance test.** A counting Plugin sees one credential document at load, prior to any attachment. Open two workspaces with different selections. Assert the exact settings, attachment counts, run counts and reverse teardown. Place a harmless marker library beside a prompt. Opening, checking and running that directory must never execute it. Check failures with distinctive secret values across all outputs.

## 6. Bind roles once per run and propagate context requirements upward

**The entry prompt and every prompt it executes share one role-to-model map.** A workspace supplies defaults. A caller may choose different models for two independent runs, including two concurrent runs in one workspace. Calling `execute` never selects a new route. There is no filename-specific model routing table.

Resolve each role once, in descending priority.

1. An explicit request role. For `default` this beats `--model` or MCP `model`.
2. The explicit request model, for `default` only.
3. The workspace's `[models]` defaults, if any.
4. Application defaults, including `RUNVIL_MODEL` ahead of a stored default.
5. Existing selection and fallback rules. Unassigned roles use the run's default model.

In [Agent routing](../../runvil-agent/crates/agent-host/src/runner/broker.rs), apply this precedence before building the broker. Pass the existing `ModelSelection` through `RunSetup`. Keep the [Harness resolver](../crates-harness/harness-runner/src/harness.rs), `RunParams::with_models` and the [recorded role map](../crates/runvil-journal/src/history_codec/models.rs). A prompt can specify requirements for a role, never the endpoint that fills it. A local `models.use` changes the current selection in the calling chain. A child starts on the same run-wide `default` binding and returning leaves the caller's selection intact.

For each role, the entry requires the **largest** `min_context` declared anywhere in its reachable `prompts:` graph, even along a branch Lua never takes. Minima are in tokens. A larger parent minimum survives a smaller child minimum. Requirements on different roles stay independent. If several roles resolve to the same deployment, its actual window must satisfy all of them.

| Prompt | Direct links | Declared `strong` minimum | Effective `strong` minimum |
|---|---|---:|---:|
| `review.md` | `outline.md`, `lint.md` | 32,768 | 131,072 |
| `outline.md` | `summarize.md` | 65,536 | 131,072 |
| `summarize.md` | none | 131,072 | 131,072 |
| `lint.md` | none | 16,384 | 16,384 |

The root's [`Prompt::linked()`](../crates-engine/runvil-prompt/src/prompt.rs) already supplies every reachable descendant once. [`ChainState::root` and `Requirements::fill_model_set`](../crates-engine/runvil-runtime/src/execute/context.rs) check the root and each descendant against the same `params.models` before Lua runs. Checking every minimum against that one binding enforces the maximum transitively. Preserve that behavior and the source of each diagnostic. Avoid a second traversal, changes to frontmatter or a public requirements API for this rule.

**Baseline verified on the existing Agent CLI.** A [workspace test](../../runvil-agent/crates/runvil-agent/tests/it/providers.rs) with a 400,000-token deployment accepted a grandchild minimum of 400,000. At 400,001 the entry failed with `requirements_unmet` and named the grandchild, even when the entry returned immediately. A file outside the graph imposed no limit. This exercised local model metadata and Lua only, with no inference request.

**Acceptance test.** With a 65,536-token `strong` model, the example fails at the first step with `requirements_unmet`, naming `summarize.md`, the role and required versus actual window. No Lua, inference or tool call runs. An unknown window also fails a declared minimum. Exactly 131,072 succeeds. Verify the same IDs in every prompt, an unbound `strong` falling back to `default`, a cycle, a shared descendant, an unrelated workspace file with a larger minimum and two independent role overrides. Preserve the existing model-free offline behavior and per-prompt thinking checks.

## 7. Prepare a catalog before Lua runs

The Harness already waits for [`Pack::ready`](../crates-engine/runvil-plugin/src/pack.rs) concurrently and supports cancellation. Connect the C contract to that wait. A [render](../../runvil-plugin-api/crates/runvil-plugin-sdk/src/pack.rs) runs synchronously, separately for the offered sets, after Lua chose the offers. Render-only tools have no Lua catalog identity. Discovery there would be too late for `mcp:offer`.

### SDK surface

```rust
pub enum Preparation {
    Required,
    Extra,
    Restore { tools: Vec<ToolInfo>, metadata: Value },
}

// New default on runvil_plugin_sdk::Pack
fn prepare(&self, mode: Preparation)
    -> Option<BoxFuture<'static, Result<Value, Refusal>>>
{
    None
}
```

The result is public, journal-safe catalog metadata, normally `null`. A dynamic Pack uses it to restore information missing from `ToolInfo`, such as exact external names. It installs the immutable catalog in its run instance before returning success. Static Packs keep their existing `tools()` and implement nothing new. On restore, a static Pack regenerates its tools, so the Harness can still detect a changed installation.

A dynamic Pack returns an owned future holding its shared state. The SDK keeps it beside the Pack until completion or deletion and calls `tools()` once after success. A static Pack returns `None` and publishes its tools immediately. `Plugin::tools(pack)` remains the independent help query. No runtime handle crosses the ABI.

### C contract and loader

Implement the credential, attachment and preparation changes together in [`runvil-plugin-sys`](../../runvil-plugin-api/crates/runvil-plugin-sys/src/lib.rs) and the SDK. The Plugin API repository requires an exact contract revision for a changed 0.x layout. Coordinate 0.12 → 0.13 there, regenerate the header using `cargo xtask header` and align every consumer. Leave Core crate, schema and format versions alone.

1. Keep existing verb numbers and field positions. `RV_PACK_NEW` either completes immediately or hands the loader a pending instance with no tools. Only the latter requires `RV_PACK_PREPARE`. One preparation can be outstanding per instance. `RV_PACK_DELETE` also cancels unfinished work.
2. Use the extended `RvPackNewArgs` for both verbs with size, mode, context, `RvWaker`, borrowed saved catalog and metadata JSON for restore, `refuse`, `add_tool` and an optional single `set_metadata` callback. Use empty inputs for fresh preparation. Validate struct sizes, mode, UTF-8, bounds and callback ownership. Use the existing per-tool limits, cap total data before allocation and test exact boundary values. Copy retained inputs before returning. The SDK and loader agree on Pack-local names without a stamped `pack`.
3. Drive preparation through [`EntryPack`](../crates-harness/harness-plugin-loader/src/pack.rs) in `ready()`. Reuse tool-step parking and wake ownership. `RV_PENDING` publishes nothing. Wake before return must schedule a repoll. Stage output only on the final successful step. Reject partial, duplicate or invalid output atomically. A refusal makes only that Pack unavailable for this run. Catch panics at the boundary.
4. On abandonment cancel a pending preparation once, drop its future, then delete the Pack. A late wake has no effect. Never hold a loader lock across a foreign call or a Plugin lock across a wake. Join all workers before unloading a library. Test immediate completion, pending, synchronous wake, cancellation races, refusal, invalid payloads and cleanup with the SDK test driver and real loader.
5. [PackSet::make](../crates-harness/harness-runner/src/packs.rs) already knows the declared names across the graph. Preserve that fact through creation. Supply `Required` when any prompt declares the Pack, `Extra` for the remaining enabled Packs, and `Restore` for saved catalogs. Treat standalone `RunHandle::new_pack` as `Required`. Update its documentation and every direct caller to await `ready()` before reading `tools()`. Repeated waits after success return immediately without a second publication.
6. Keep the [Rust Pack](../crates-engine/runvil-plugin/src/pack.rs) readiness signature. Add a default `catalog_metadata(&self) -> Value` returning null, overridden by the loader to expose the validated result to `RunPacks::manifest`. Carry the preparation input through an internal loader constructor. No Plugin-specific types enter the Engine.

Rebuild all linked and library Plugins against this contract. An old binary must fail version negotiation before the Plugin reads extended arguments.

## 8. Build the MCP client as a separate Plugin

Create `runvil-plugin-mcp` with the linked and loadable forms used by [Web](../../runvil-plugin-web/crates/plugin-web/Cargo.toml). Give its crate a distinct package identity so a comparison executable can depend on both clients. Use the SDK, `rmcp`, and a private Tokio runtime. Keep the provider protocol, transports and server configuration out of Core. Agent's `agent-mcp` serves requests **to** Agent. This new Plugin connects **from** Agent to other servers.

### Server lifetime

- **Load.** Read `mcpServers` once. One configured name is one namespace. Parse each entry independently, expanding `${env:NAME}` and `${userHome}` once. Retain [existing validation and redaction](../crates/plugin-mcp/src/entry.rs). Start one supervised connection per authorized server concurrently on the Plugin runtime, before any Host is needed. Return promptly. Never delay registration for a handshake.
- **Share.** A single supervisor owns startup, reconnect and the latest complete catalog. All Hosts that select a server share it. Never key a connection by a tool name or URL alone. Reject conflicting credentials for the same effective destination in this release. Treat a stdio launch's executable, arguments, fixed working directory and environment as relevant identity. Do not combine stateful processes solely because they run the same program. Share only servers configured for application-wide state.
- **Prepare.** Intersect the Host's server selection with the run's permitted capabilities. `Required` waits concurrently for first success, first failure or a common deadline. `Extra` takes only complete catalogs already available, immediately. A prompt that depends on MCP should declare `uses: [mcp]`. A failed server contributes a sanitized status and no partial tools. Other servers remain usable. An empty selection yields an empty catalog. If every selected server failed, report the affected names and reasons to a requiring run. A canceled waiter releases only its own wait.
- **Refresh.** Validate every page before publishing a namespace. Keep [the existing bounds](../crates/plugin-mcp/src/server.rs) of 64 pages, 1,000 tools and 2 MiB per server, a two-minute initial attempt and a five-minute call deadline. Refuse cursor cycles and duplicate names. Start retry delays at one second and double up to one minute. A disconnect, invalidation or successful refresh affects future snapshots. On reconnection verify the frozen name and schema before dispatch, or fail the call. Never resubmit a tool with an unknown outcome.
- **Shutdown.** Cancel outstanding work, close transports, terminate and reap owned subprocess trees, join runtime threads and release wake handles before unload. Final destruction can occur on a runtime thread. Reuse the Web Plugin's approach to safe teardown. Closing one workspace never kills a shared connection.

### Two transports, one catalog

Port the HTTP adapter, bounds, cancellation, content conversion and fixture behavior from the existing client, leaving its source intact. Use the [MCP transport rules](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports) for the negotiated protocol, including compatibility tests against Agent's earlier protocol. Exercise [tool listing](https://modelcontextprotocol.io/specification/2026-07-28/server/tools), pagination and calls through both transports.

| Entry | Behavior and failure tests |
|---|---|
| `url` and optional `headers` | Streamable HTTP with no redirects, protected protocol headers, URL scrubbing, JSON and streamed responses, cancellation during startup and mid-call. Continue to reject legacy SSE-only endpoints. |
| `command` and optional `args`, `env`, `cwd` | Start an approved command directly with literal arguments, a controlled environment and an explicit working directory independent of runs. Reserve stdout for protocol frames. Discard child stderr at the OS boundary. Test process exit, invalid frames, hung children, cancellation and descendants. |

Use `rmcp`'s child-process transport. Add process groups on Unix and job objects on Windows where needed. Resolve launchers at startup. For a Windows shim that requires a shell, resolve a safe executable form or reject it with actionable guidance. Never concatenate arguments into a shell command. A local server receives only its configured environment, never the credential document. Follow the [MCP local server guidance](https://modelcontextprotocol.io/docs/2026-07-28/tutorials/security/security_best_practices). Interactive authorization and server-initiated workflows are separate work.

### Publish real tools

For each permitted `(server, original name)`, publish one `ToolInfo`. Preserve title, description fallback, input and optional output schema, and behavior hints. A server cannot grant itself trusted output or set Runvil execution flags. Reject invalid schemas and oversized definitions before registration. Bound the aggregate across servers. Sort by exact server name and tool name. Keep the complete route table with the run.

The [loader](../crates-harness/harness-plugin-loader/src/pack.rs) accepts a single local name segment and limits both local and wire names to 64 bytes. For simple lowercase alphanumeric words separated by single underscores, join the two names with `__`. Thus `github` and `get_issue` become `mcp/github__get_issue` and `mcp_github__get_issue`. For an unsafe or long pair use `x_` followed by 56 hexadecimal digits of SHA-256 over the JSON array of the two original strings. This form never contains the double separator. Include the wire prefix in the budget. Check both names for collisions and refuse ambiguity. Never derive a dispatch target by splitting a wire name.

Delegate listing, search and dynamic dispatch to the Engine. Keep the [existing result conversion](../crates/plugin-mcp/src/server.rs) and mark remote content untrusted. Validate call arguments and check the exact frozen route and current authorization on invocation. Keep remote errors and diagnostics separate. Do not assume the untrusted result envelope protects descriptions sent directly as static schemas. Include only approved servers and let the prompt author decide what to promote.

### A native Lua prelude for promotion

A section in a prompt with `uses: [mcp]` can write the following before its first loop.

```lua
tools.offer_dynamic("mcp")
mcp:offer("github", "get_issue")
mcp:offer("linear")
```

With GitHub tools `get_issue` and `list_issues` and Linear tool `search`, the model sees `mcp_github__get_issue` and `mcp_linear__search` directly. Only `mcp_github__list_issues` remains in the Dynamic Set. The Engine supplies its two discovery tools while that set has members.

Implement `Pack::open` with the [SDK Lua bridge](../../runvil-plugin-api/crates/runvil-plugin-sdk/src/lua.rs). Create one `mcp` userdata per [section VM](../crates-engine/runvil-lua/src/prelude.rs). Retain the immutable, authorized name index and the VM's original `tools.offer` function through a userdata user-value slot. Never retain temporary `LuaValue` handles in Rust across callbacks. The method accepts a server and optionally an exact original tool name. A namespace is the configured server name. Resolve the whole selection first, then call `tools.offer` once with an array of catalog IDs. No yielding, I/O or shared selection state.

Repeated offers are idempotent. The same method without a prior dynamic offer selects just those static tools. `tools.offer("mcp")` selects all. Declaring `uses:` alone offers nothing. Unknown or unready names fail before changing the offer list. Respect the existing freeze error after the first loop. Test both orders, two servers with identical tool names, unusual names, malformed data, every tool promoted, direct Lua calls by ID, linked prompts and concurrent sections with different offers.

## 9. Replay and offline execution

The [journal](../crates/runvil-journal/src/session/startup.rs) compares a newly prepared Pack manifest against the recorded one. With live MCP discovery, even an unrelated change at a server could prevent replay. A frozen catalog is part of the run's inputs.

**Record and restore.** Extend `RunPacks::manifest` with the optional preparation metadata per winning Pack. For MCP save the exact name-to-ID mapping, public server status codes and a nonsecret destination identity alongside the existing definitions. Omit mutable diagnostics, headers, paths, credentials and process handles. Do not retain arbitrary server errors. Reapply bounds and validate identities, indices, uniqueness and schemas when decoding.

Add a default `RunHistory::recorded_packs(&self) -> Result<Option<Value>, Error>` returning `None` beside [`models()`](../crates-harness/harness-runner/src/history.rs). Implement the same saved-prefix rules as `saved_models`. The Harness reads it before preparation, checks the trusted Plugin roster and passes each instance only its own saved tools and metadata. On `Restore` the MCP Plugin recreates its lookup table without contacting a server. Compare the resulting manifest through `prepared` as today. Restore recorded unavailability as well. A mismatch or incomplete prefix fails before stepping. The existing model snapshot already carries the single shared role map.

**Startup modes.** Make the choice once in the application launcher, before load.

| Invocation | Credential and connection behavior |
|---|---|
| Fresh live CLI run or daemon | Freeze authorized credentials and start configured services at load. A later daemon check or replay causes no new discovery of its own. |
| CLI help, check, offline or complete recorded playback | Load approved code with an empty credential document. No keyring, startup connections or children. Validation checks syntax and installed Packs, leaving server availability to live execution. Recorded catalogs can reconstruct preludes. |
| CLI continuation that can perform live work | After journal preflight, resolve the live document once and suppress automatic MCP startup until the first authorized live MCP operation. Keep recorded work free of live effects. |

Classify a CLI replay from [journal preflight](../../runvil-agent/crates/agent-host/src/runner/journal.rs). Only a complete terminal prefix without an edited graph or live suffix qualifies for playback alone. An explicit offline request always stays offline. In the empty-document mode, check configured server names for syntax and use the workspace list to restrict restoration. No server is available for live calls. A recorded endpoint never fills an absent configuration.

Use an application-supplied, nonsecret MCP startup setting in the load document for deferred connection startup. Keep it outside `mcpServers`. A live-capable CLI continuation can therefore read credentials earlier than [today's deferred services](../../runvil-agent/crates/agent-host/src/runner/live.rs). Document that cost. Never upgrade an empty credential document in place. Install the existing `LiveServices::prepare_tool` guard for fresh offline requests in a live daemon as well as for continuations. Deny Brave search and MCP dispatch by Pack and tool ID before execution, and use the offline broker for inference. Do not reconfigure other runs.

**Live boundary.** Use archived sources by default and preserve the selected workspace's restrictions. Record effective nonsecret grants and reject broadening on a nonempty prefix. An archive cannot authorize a directory, load a library or supply a connection target. Check every live destination against current configuration and the recorded identity, schema and role map. Preserve [Agent's continuation check](../../runvil-agent/crates/agent-host/src/runner/live/continuation.rs). Replace the assumption that every linked Plugin is stateless with an explicit list of known-safe Plugins. Block live MCP continuation after skipped stateful calls unless safe resumption is established. A fork at record zero may reselect settings and rediscover tools. Explain that it repeats work, including writes.

**Acceptance test.** Record both static and dynamic calls, shut down the fixture servers, change the workspace and replay the original graph. Verify identical offers and answers, zero external starts or sends in playback, and an actionable refusal before a forbidden live suffix. Test a tampered catalog, changed server behind the same name, stripped grants, unreachable credentials, cancellation during restoration and a fresh zero-record fork.

## 10. Teach the model the workflow through live documentation

A model starting with only the MCP server instructions and tool search must be able to create a collection, discover its entries, run one in the right workspace and recover from a stale ID. Ship documentation with each command. The live [workspace topic](../../runvil-agent/docs/workspaces.md) and [language chapter](../../runvil-docs/src/language/18-workspaces.md) contain the two-file example below.

### Run a collection of prompts

For one file, pass its path as `prompt` to `runvil_run`. For Markdown in memory, pass `source`. To reuse a directory of prompts, open a workspace.

**Create the files.** Use your editor or file tools to make a directory named `greetings`. Save these two files there. No configuration file is required. `runvil_open` reads existing files and never creates or overwrites them.

`main.md`

````markdown
---
runvil: 0
name: main
description: Ask the greeting prompt for its result
prompts: [hello.md]
---

## Run

```lua
return execute("hello.md", {})
```
````

`hello.md`

````markdown
---
runvil: 0
name: hello
description: Return a greeting
---

## Run

```lua
return "hello"
```
````

**From the command line**, run `runvil --workspace ./greetings main.md --offline` from the parent directory. Expect `hello`. The workspace lasts for this invocation.

**From an MCP client**, keep one session for the following calls. Replace the example directory with the absolute path to the directory you created. Read `structuredContent` when present, otherwise read the JSON in the text result. An example open result is `{"workspace":"ws_1","prompts":["hello.md","main.md"]}`. In every later call, replace `ws_1` with the exact `workspace` value you received.

| Step | MCP tool and arguments | What to do with the result |
|---|---|---|
| Open | `runvil_open` `{"directory":"/prompts/greetings"}` | Save `workspace`. Expect `prompts` to include `hello.md` and `main.md`. |
| Query | `runvil_get_workspace` `{"workspace":"ws_1"}` | Look at `prompts`, `models`, `plugins`, `packs`, `mcp.servers` and `files`. Here `config` is null. |
| Check | `runvil_check` `{"workspace":"ws_1","prompt":"main.md"}` | Expect `ok: true` and `included_prompts: 1`. Fix any errors before executing. |
| Run | `runvil_run` `{"workspace":"ws_1","prompt":"main.md","offline":true}` | Expect `output` to be `hello`. This example needs no model. |
| Wait if running | `runvil_inspect` `{"job_id":"job-from-run","wait_seconds":25}` | Use the actual `job_id`. Poll until the job finishes. Do not submit another run. |
| Close | `runvil_close` `{"workspace":"ws_1"}` | Discard the handle. Use `runvil_cancel` with a job ID if you also mean to stop a job. |

Keep `workspace` on both check and run. Without it, `prompt` is a filesystem path. With it, choose an exact name from `prompts`. Supply `workdir` separately for tool access to a project. A recorded `run_id` identifies a journal run. Neither a `run_id` nor a `job_id` selects a workspace.

If a name is missing, query the workspace again. After editing files or `runvil.toml`, reopen the directory and use the new ID. Close the old workspace once the new one opens successfully. If the session ends or the ID is unknown, open again in a live session. Check any existing job before retrying work. A new session cannot reuse an old workspace ID.

### Make the walkthrough discoverable

Add a short instruction to the MCP initialization response. It must give a model enough information to find the tutorial even when its client exposes only tool search.

> Single prompts need no workspace. For a directory, call `runvil_doc` with `{"topics":["workspaces"]}`. Pass `directory` to `runvil_open`. Use the returned `workspace` with `runvil_get_workspace` to list prompts and settings. Pass that `workspace` and a listed `prompt` to both `runvil_check` and `runvil_run`. Release the ID with `runvil_close`.

| Surface to update | Required behavior |
|---|---|
| [Initialize instructions](../../runvil-agent/crates/agent-mcp/src/protocol.rs) | Keep `SERVER_INSTRUCTIONS` under 1,500 bytes. Name `runvil_doc` with topic `workspaces` and the open → get → check → run → close sequence. Say the ID must accompany the prompt name. Keep single-prompt and job guidance. |
| [Live tool catalog and handlers](../../runvil-agent/crates/agent-mcp/src/tools.rs) | Add `runvil_open`, `runvil_get_workspace` and `runvil_close`. Describe required inputs, returned fields and which subsequent tool consumes each ID. Update check, run, replay, step, continue, inspect, models and doc descriptions wherever arguments or scope change. Call out that `runvil_inspect` handles jobs and recordings. Keep the flat schema constraints. Explain exactly-one-of rules in field descriptions and enforce them in the handler. |
| [Agent help renderer](../../runvil-agent/crates/agent-host/src/runner.rs) | Include `docs/workspaces.md` once as the Agent-owned `workspaces` topic. Advertise it in the no-topic index. Serve it in `all`, mixed topic queries, `runvil doc workspaces` and `runvil_doc` with `{"topics":["workspaces"]}`. Include the optional TOML example, property definitions, errors and role inheritance. Keep `cli` available. Neither topic becomes an executable Pack. |
| [MCP resources](../../runvil-agent/crates/agent-mcp/src/resources.rs) | Route `runvil://docs/workspaces` through the existing topic template. Link it from `runvil://docs/index` and `runvil://docs/model-card`. Show active application defaults from the startup snapshot in `runvil_models` and `runvil://models/roles`. Refer callers to `runvil_get_workspace` for scoped defaults. No store reopen or server discovery for help. |
| [Model card](../../runvil-agent/docs/model-card.md) and [CLI reference](../../runvil-agent/docs/cli.md) | Give `--help-model` readers a short example and a pointer to full help. Document the three entry forms, input conflicts, CLI workspace invocation, optional configuration and stale ID recovery. Keep workspace administration separate from the `mcp` Pack's outbound tool access. |

### Update the Runvil guide in `runvil-docs`

Write a numbered chapter, `src/language/18-workspaces.md`, with the two-file walkthrough above, the equivalent CLI invocation, the optional manifest from section 4 and the context example from section 6. Explain that a directory supplies prompts, `workdir` supplies project files and only the application installs Plugins. Use a link from the [introduction](../../runvil-docs/src/introduction.md) so readers can find it without reading the entire language guide.

Update [execution](../../runvil-docs/src/language/04-how-a-prompt-runs.md), [models](../../runvil-docs/src/language/10-models.md), [tools](../../runvil-docs/src/language/12-tools.md) and the [quick reference](../../runvil-docs/src/language/17-quick-reference.md). Replace stale examples of the old MCP Pack at cutover. Explain how the MCP client Plugin's `mcp:offer` relates to the Static Set and Dynamic Set. Follow [the guide's authoring rules](../../runvil-docs/CONTRIBUTING.md) for fences, paragraphs and generated navigation.

The [site assembler](../../runvil/guide/build.py) picks up numbered language chapters. It now includes the workspace topic in the CLI book and the new Plugin help in the Pack reference. The checkout is declared in [site CI](../../runvil/.github/workflows/site.yml). From `runvil` with sibling checkouts run `python3 -m unittest discover -s guide -v` and `python3 guide/build.py --books-only`. Verify navigation, links, code fences and the rendered calls in both books.

### Verify what a model sees

Extend [the MCP server tests](../../runvil-agent/crates/agent-mcp/tests/mcp_server.rs) to use a fresh session and discover the workflow through `initialize`, `tools/list` and `runvil_doc` with no topics. Check the 12 sorted tool names, accurate annotations, existing schema limits and both structured and text results. Read the topic via CLI, MCP tool and URI. Compare the instructions, examples and argument names. Extract the two published prompts into a temporary directory and execute the documented sequence over HTTP and the stdio bridge using returned IDs. Check isolation from a second session, stale-ID recovery, no side effects from get or help and successful standalone execution without opening anything. A broken example or undiscoverable help topic blocks release.

## 11. Implementation order and release gates

Each change carries its tests and the help that explains its public behavior. Keep the [existing Rust client](../crates/plugin-mcp/src/lib.rs) and its fixtures working throughout.

| Order | Change and reason | Evidence required before proceeding |
|---|---|---|
| 1 | Pin the caller examples in Agent and add counting, delayed and refusing test Plugins in the SDK and Core. Capture existing linked-prompt behavior first. | Default file works, a sibling executes, context propagates and the directory-loading regression is captured for step 3. |
| 2 | Update the Plugin contract, SDK and loader together. Migrate all linked and loadable consumers, including Std, URLs, Lexical, Web, Bashkit and test Plugins. | Header generation, C and C++ layout checks, version rejection, SDK test driver and both loading paths agree. |
| 3 | Move credential and installation decisions to Agent startup. Build the default Host, migrate Web and add inline input. | One load before any attachment, standalone CLI and MCP parity, help and offline operation without credentials, the marker library stays unloaded and secrets stay out of diagnostics. |
| 4 | Add workspace open, get, selection, file policy, role defaults and session ownership. Ship the live model tutorial and matching guide chapter with these commands. | Two workspaces, concurrent jobs, query isolation, close races, restricted extras, transitive context and the documented walkthrough pass. |
| 5 | Add the independent MCP repository. Port HTTP first, then implement the native prelude, stdio and process cleanup. | Shared HTTP and stdio fixtures test discovery, calls, promotion, timeouts, reconnection and cancellation on Windows and Unix. |
| 6 | Complete restoration and live continuation checks. | Offline replay reproduces the exact tool list and refuses unsafe live requests before dispatch. |
| 7 | Compare old and new in separate test applications, then enable the new registration in Agent. | Identical remote routes, arguments, converted results, error classes and redaction for equivalent operations. Verify the intended differences in discovery and stdio separately. |

**Cutover and rollback.** Both implementations can coexist in source. They cannot both register `runvil/mcp` in one registry. Use the same Pack ID in separate test configurations so comparisons exercise the real names. The [Agent linked list](../../runvil-agent/crates/agent-host/src/runner/plugin_sets.rs) now includes the new MCP client through a single registration. Removing that line restores Agent's prior selection. Embedders using the old installer switch only their registration back. Do not remove the old crate, change its tools or run two copies against real servers to compare writes.

**Documentation and builds.** Complete section 10 in Agent, `runvil-docs` and the site alongside the corresponding implementation. Update Core's [Host](../decisions/harness-and-host.md), [Pack](../decisions/tools-and-packs.md) and [model](../decisions/models-and-conversations.md) decisions, plus [language](../docs/language.md), [tool](../docs/engine/tools.md) and [model](../docs/engine/models.md) help. Embed `docs/plugin-mcp.md` in the new Plugin.

Use the [Plugin API checks](../../runvil-plugin-api/AGENTS.md), the full [Core verification list](../AGENTS.md) including both public API listings, and [Agent's sibling workflow](../../runvil-agent/CONTRIBUTING.md). Add the new repository to the local build matrix. Verify sibling builds first, then align pinned revisions and lockfiles in dependency order and repeat locked tests. Check a linked executable and a real dynamically loaded library. A passing SDK mock alone cannot verify unload or ABI layout.

**Scope of this plan.** Workspaces contain prompts and optional configuration. Only application startup can load native Plugins. Workspace-supplied commands or credentials, live credential rotation, multiple credentials for one MCP server and automatic workspace reload remain deferred.
