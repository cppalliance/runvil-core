# runvil-keys

`runvil-keys` stores API keys, endpoint settings and model role assignments for Runvil applications.

The Host chooses which sources to use. The crate reads environment variables, the OS keyring and an encrypted fallback vault. The Host decides where to send requests.

## Selecting and editing an account

Use `KeyStore::provider(query)` to select an account once. The returned `Provider` handle remembers whether the account is built in or custom and rechecks custom endpoints under the write lock before editing. Use `provider.status()`, `provider.set_key(key)`, `provider.set_base_url(url)`, and `provider.clear_key()`. Deleting a custom server and its key uses the separate `provider.remove_custom_endpoint()` operation so clearing a credential never removes a server definition.

Writes through clones of one `KeyStore` share a lock from lookup through validation, saving, and fallback cleanup, including key writes because the encrypted vault rewrites one file for all accounts. Independently opened stores and separate processes need their own coordination.

`upsert_custom_endpoint` returns `SavedEndpoint` with separate `settings_storage` and `key_storage` locations because settings and keys can land in different backends. `set_base_url`, `set_role`, `update_roles`, and `replace_roles` return `Option<StorageKind>` (`None` when clearing removed the last setting). When a composite write or fallback cleanup fails after a commit, `ErrorFact::Reason` reports `endpoint_saved_key_failed` (retry just the key) or `write_outcome_uncertain` (reload before retrying). Encoding an oversized settings edit returns `edit_too_large` and keeps existing settings intact; decoding an oversized stored blob returns `config_too_large`.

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

## Hugging Face Hub

`huggingface` (aliases `hf` and `hugging-face`) is an asset provider. The Host gets a validated Hub root, optional bearer token and source from `ResolvedSecrets::huggingface`. Public downloads work anonymously. Hub credentials never create inference routes or change Brave Search. An invalid URL leaves the Hub absent and puts `huggingface` in `invalid_endpoint_urls`.

The default root is `https://huggingface.co`. Use [`HF_TOKEN`](https://huggingface.co/docs/huggingface_hub/en/package_reference/environment_variables#hftoken) for a Hub access token and [`HF_ENDPOINT`](https://github.com/huggingface/huggingface_hub/blob/main/src/huggingface_hub/constants.py) for a Hub mirror, including its path prefix. To authorize an environment token for a mirror, set both variables. An environment token alone applies only to the default Hub.

For persistence, set the root with `set_base_url("hf", Some(url))` before calling `set("hf", token)`. Each saved token records its approved root in the same secret account. Changing the root alone leaves the token stored but unavailable at the new destination. Status sets `saved_for_other_url` so the console can still offer removal. Re-enter the token to authorize the new root. Removing the token retains the URL. Hub roots require HTTPS except on loopback. Strip authorization on redirects outside the approved root.

After any [catalog](providers.toml) edit, update the Agent credentials console and run its [browser tests](../../../runvil-agent/CONTRIBUTING.md#test-the-credentials-console) against a local build.
