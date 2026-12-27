# runvil-keys

`runvil-keys` stores API keys, endpoint settings and model role assignments for Runvil applications.

The Host chooses which sources to use. The crate reads environment variables, the OS keyring and an encrypted fallback vault. The Host decides where to send requests.

## Selecting and editing an account

Use `KeyStore::provider(query)` to select an account once. The returned `Provider` handle remembers whether the account is built in or custom and rechecks custom endpoints under the write lock before editing. Use `provider.status()`, `provider.set_key(key)`, `provider.set_base_url(url)`, and `provider.clear_key()`. Deleting a custom server and its key uses the separate `provider.remove_custom_endpoint()` operation so clearing a credential never removes a server definition.

When a user supplies both values, save them together:

```rust
let provider = store.provider(query)?;
let (settings_storage, key_storage) = provider.set_key_and_base_url(key, url)?;
```

Settings and keys can land in different backends. `upsert_custom_endpoint` returns both locations in `SavedEndpoint` when given a key. A blank URL follows `set_base_url`: it clears a built-in override and keeps a custom URL. The settings location is `None` when clearing removes the last setting. The same rule applies to `set_role`, `update_roles`, and `replace_roles`.

Use a single writer per credential store. Share one `KeyStore` and its clones to serialize edits from lookup through validation, saving and fallback cleanup. The vault rewrites one file for all accounts. The Host coordinates independently opened stores and separate processes, and keeps reads that need a consistent key and URL outside an edit.

## Recovering from an interrupted save

`set_key_and_base_url` and `upsert_custom_endpoint` with a key validate both inputs and encode settings before changing storage. The two accounts commit separately. When the destination changes, the store first removes the old model or search key from both backends. Even if the next step fails, reopening cannot pair that key with the new URL. Hub tokens already record their approved root. A URL-only edit or a custom upsert with a missing or blank key retains the credential. The Host must get explicit approval before using a retained or environment key at a different destination.

- If removing the old key fails, the store stops before publishing the URL. If saving settings fails after removal, the error reports the removal. Reload and retry both values.
- `ErrorFact::Reason = "endpoint_saved_key_failed"` means the settings were saved and the key write failed before commit. Retry `provider.set_key(key)` for that destination.
- `write_outcome_uncertain` means a write or cleanup may have committed. Reload and check the destination and credential status before retrying.
- `edit_too_large` leaves the existing settings and key intact. `config_too_large` means the stored settings exceed the decoding limit.

## Resolving settings and discovering models

Use `KeyStore::resolve()` for the default environment-first policy, or `KeyStore::resolver()` with `.environment_only()` and `.with_environment(reader)` to control sources explicitly. Every service uses the same rules:

- `ResolvedSecrets::endpoints` holds valid direct model routes (including unconfigured routes so missing-key diagnostics work).
- `ResolvedSecrets::brave()` and `ResolvedSecrets::huggingface()` hold each service's validated `BaseUrl`, optional `SecretString`, and credential source. `ResolvedSecrets::brave_key_configured()` reports whether a Brave key was present even when an invalid URL kept `brave()` empty.
- `ResolvedSecrets::invalid_endpoint_urls` and `endpoint_error(id)` keep per-provider URL errors local without falling back. An invalid OpenAI URL is recorded under both `openai` and `openai-responses`.
- `KeyStore::model_sources()` and `ResolvedSecrets::model_sources()` return one `ModelSource` per listing owner (`Ready`, `Unconfigured`, or `Invalid`). OpenAI appears once so one `fetch_route_models()` call covers both Chat Completions and Responses.
- `Provider::model_endpoint()` resolves a single model provider for discovery, returning `Ok(None)` when it has neither a key nor an explicit loopback URL.
- `KeyStore::endpoints()` returns only configured model routes and fails on any invalid model route.

Listing never probes a server. Saving a catalog default URL with `set_base_url` explicitly configures that local route. A blank URL or `None` clears a built-in override and leaves a custom endpoint unchanged.

## Roles and resets

Use `KeyStore::role`, `set_role`, and `update_roles` with `runvil_types::ModelRole` for programmatic reads and partial edits. Omitted roles stay unchanged and `None` clears a role. Use `replace_roles` only for intentional bulk replacement from text names; it rejects unknown roles and duplicate canonical spellings before writing. `parse_role` normalizes a single role name and `validate_http_base` returns a validated `BaseUrl`. Custom endpoints use `runvil_providers::Dialect` directly.

If the settings blob is damaged, `KeyStore::reset_settings()` deletes just the `config` account without decoding it. Reapply URL overrides, custom endpoint definitions and roles. All keys remain stored, including custom keys. Get explicit approval before sending a retained key to a different destination, including a restored catalog default or a recreated endpoint.

## Migrating from the previous API

- Replace `lookup_provider` plus `status_for`/`remove(&entry.id)` with `store.provider(query)?` and its handle methods (`clear_key` vs `remove_custom_endpoint`).
- Replace `resolve_for_run(include_store)`, `resolve_for_run_with_env`, and `endpoints_with_env` with `store.resolve()` or `store.resolver().environment_only().with_environment(reader)`.
- Read Brave settings from `settings.brave()` instead of `brave_key` plus a separate `effective_base_url` call.
- Replace string-based `set_role` calls with `ModelRole`, and use `update_roles` instead of whole-form `replace_roles` for partial edits.
- Replace `CustomDialect` with `runvil_providers::Dialect` and expect `BaseUrl` from `validate_http_base`.
- Handle `SavedEndpoint` from `upsert_custom_endpoint`.

## Outbound MCP servers

Use `store.mcp_servers()` for masked status rows and `store.add_mcp_server(name, input)` to create a server. Select an existing entry with `store.mcp_server(name)` to call `set_enabled`, `update`, `resolve`, or `remove`. Call `store.config_usage()` to read the compressed `config` account's stored byte count against the 2,560-byte native keyring threshold before vault fallback.

Server definitions live in `config` without secret values. Header and environment values live under separate `mcp:<sha256>` accounts bound to the resolved destination (expanded URL preserving trailing slashes, or canonical executable, expanded arguments, and canonical working directory). Changing an environment variable or `PATH` resolution invalidates the binding and withholds retained secrets until fresh values are entered.

For either transport, include `limits` in `McpServerInput` to replace the server's execution overrides, for example `{"limits":{"callTimeout":60,"maxConcurrentCalls":2,"queueCapacity":4}}`. Omit `limits` to keep the current overrides on update, or send `{"limits":{}}` to restore the Plugin defaults. Status shows configured overrides in `spec.limits`. `ResolvedMcpServer::to_json()` places them beside the transport fields for the Plugin. Changing limits preserves the destination binding.

Each override is a whole number. `startupTimeout` and `callTimeout` accept 1 to 86,400 seconds, `maxConcurrentCalls` accepts 1 to 65,535 calls, and `maxResultBytes` accepts 1 to 16,777,216 bytes. `queueCapacity` accepts 0 to 65,535 waiting calls and requires `maxConcurrentCalls`.

Disabled servers are skipped by `resolve_mcp_servers()` before reading their secret accounts. Call `resolve_mcp_http_draft` to validate an unsaved HTTP probe target while enforcing the same destination check.

## Hugging Face Hub

`huggingface` (aliases `hf` and `hugging-face`) is an asset provider. The Host gets a validated Hub root, optional bearer token and source from `ResolvedSecrets::huggingface`. Public downloads work anonymously. Hub credentials never create inference routes or change Brave Search. An invalid URL leaves the Hub absent and puts `huggingface` in `invalid_endpoint_urls`.

The default root is `https://huggingface.co`. Use [`HF_TOKEN`](https://huggingface.co/docs/huggingface_hub/en/package_reference/environment_variables#hftoken) for a Hub access token and [`HF_ENDPOINT`](https://github.com/huggingface/huggingface_hub/blob/main/src/huggingface_hub/constants.py) for a Hub mirror, including its path prefix. To authorize an environment token for a mirror, set both variables. An environment token alone applies only to the default Hub.

For persistence, use `store.provider("hf")?.set_key_and_base_url(token, url)?`. Each saved token records its approved root in the same secret account. Changing the root alone leaves the token stored but unavailable at the new destination. Status sets `saved_for_other_url` so the console can still offer removal. Re-enter the token to authorize the new root. Removing the token retains the URL. Hub roots require HTTPS except on loopback. Strip authorization on redirects outside the approved root.

After any [catalog](providers.toml) edit, update the Agent credentials console and run its [browser tests](../../../runvil-agent/CONTRIBUTING.md#test-the-credentials-console) against a local build.
