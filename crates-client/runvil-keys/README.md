# runvil-keys

`runvil-keys` stores API keys, endpoint settings and model role assignments for Runvil applications.

The Host chooses which sources to use. The crate reads environment variables, the OS keyring and an encrypted fallback vault. The Host decides where to send requests.

`KeyStore::endpoints()` lists model routes with a key or an explicit loopback URL, such as a saved custom endpoint or a local URL override. Listing never probes a server. Saving the catalog URL with `set_base_url` explicitly configures it. For example, saving the Unsloth default enables its keyless route. A blank URL or `None` clears a built-in override and leaves a custom endpoint unchanged.

`KeyStore::resolve_for_run(include_store)` returns valid model routes in `ResolvedSecrets::endpoints`, including those with a missing key. `invalid_endpoint_urls` lists the IDs to reject if selected, so a bad override for one provider leaves other routes usable. `Endpoint::provider()` retains provider defaults, while `Endpoint::base_url()` gives the effective address. Brave Search has separate settings.

`endpoints_with_env` and `resolve_for_run_with_env` accept an environment reader. Environment values take priority over saved values. Passing `false` for `include_store` skips persistence and still resolves catalog routes from the environment.

`set_role` and `replace_roles` accept the names in `VALID_ROLES` with any ASCII case and save their canonical lowercase spellings.

`remove` deletes a built-in key and keeps the URL override. A repeat returns `false`. For a custom endpoint, it removes the key first, then the definition. Retry a failed settings write with the same name. After success, that name returns `unknown_provider`.

If the settings blob is damaged, `KeyStore::reset_settings()` deletes just the `config` account without decoding it. Reapply URL overrides, custom endpoint definitions and roles. All keys remain stored, including custom keys. Get explicit approval before sending a retained key to a different destination, including a restored catalog default or a recreated endpoint.

## Hugging Face Hub

`huggingface` (aliases `hf` and `hugging-face`) is an asset provider. The Host gets a validated Hub root, optional bearer token and source from `ResolvedSecrets::huggingface`. Public downloads work anonymously. Hub credentials never create inference routes or change Brave Search. An invalid URL leaves the Hub absent and puts `huggingface` in `invalid_endpoint_urls`.

The default root is `https://huggingface.co`. Use [`HF_TOKEN`](https://huggingface.co/docs/huggingface_hub/en/package_reference/environment_variables#hftoken) for a Hub access token and [`HF_ENDPOINT`](https://github.com/huggingface/huggingface_hub/blob/main/src/huggingface_hub/constants.py) for a Hub mirror, including its path prefix. To authorize an environment token for a mirror, set both variables. An environment token alone applies only to the default Hub.

For persistence, set the root with `set_base_url("hf", Some(url))` before calling `set("hf", token)`. Each saved token records its approved root in the same secret account. Changing the root alone leaves the token stored but unavailable at the new destination. Status sets `saved_for_other_url` so the console can still offer removal. Re-enter the token to authorize the new root. Removing the token retains the URL. Hub roots require HTTPS except on loopback. Strip authorization on redirects outside the approved root.

After any [catalog](providers.toml) edit, update the Agent credentials console and run its [browser tests](../../../runvil-agent/CONTRIBUTING.md#test-the-credentials-console) against a local build.
