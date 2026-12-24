# runvil-keys

`runvil-keys` stores API keys, endpoint settings and model role assignments for Runvil applications.

The Host chooses which sources to use. The crate reads environment variables, the OS keyring and an encrypted fallback vault. The Host decides where to send requests.

`KeyStore::endpoints()` lists model routes with a key or an explicit loopback URL, such as a saved custom endpoint or a local URL override. The default Unsloth address alone does not count as configuration. Listing never probes a server.

`KeyStore::resolve_for_run(include_store)` returns valid model routes in `ResolvedSecrets::endpoints`, including those with a missing key. `invalid_endpoint_urls` lists the IDs to reject if selected, so a bad override for one provider leaves other routes usable. `Endpoint::provider()` retains provider defaults, while `Endpoint::base_url()` gives the effective address. Brave and Gateway settings stay separate.

`endpoints_with_env` and `resolve_for_run_with_env` accept an environment reader. Environment values take priority over saved values. Passing `false` for `include_store` skips persistence and still resolves catalog routes from the environment.
