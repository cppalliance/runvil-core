# runvil-keys

`runvil-keys` stores API keys, endpoint settings and model role assignments for Runvil applications.

The Host chooses which sources to use. The crate reads environment variables, the OS keyring and an encrypted fallback vault. The Host decides where to send requests.

`KeyStore::endpoints()` lists model routes with a key or an explicit loopback URL, such as a saved custom endpoint or a local URL override. Listing never probes a server. Saving the catalog URL with `set_base_url` explicitly configures it. For example, saving the Unsloth default enables its keyless route and saving the Gateway default sets `ResolvedSecrets::gateway_url`. A blank URL or `None` clears a built-in override and leaves a custom endpoint unchanged.

`KeyStore::resolve_for_run(include_store)` returns valid model routes in `ResolvedSecrets::endpoints`, including those with a missing key. `invalid_endpoint_urls` lists the IDs to reject if selected, so a bad override for one provider leaves other routes usable. `Endpoint::provider()` retains provider defaults, while `Endpoint::base_url()` gives the effective address. Brave and Gateway settings stay separate.

`endpoints_with_env` and `resolve_for_run_with_env` accept an environment reader. Environment values take priority over saved values. Passing `false` for `include_store` skips persistence and still resolves catalog routes from the environment.

`set_role` and `replace_roles` accept the names in `VALID_ROLES` with any ASCII case and save their canonical lowercase spellings.

`remove` deletes a built-in key and keeps the URL override. A repeat returns `false`. For a custom endpoint, it removes the key first, then the definition. Retry a failed settings write with the same name. After success, that name returns `unknown_provider`.

If the settings blob is damaged, `KeyStore::reset_settings()` deletes just the `config` account without decoding it. Reapply URL overrides, custom endpoint definitions and roles. All keys remain stored, including custom keys. Get explicit approval before sending a retained key to a different destination, including a restored catalog default or a recreated endpoint.
