//! Public API compatibility with the original Agent credential store.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use runvil_keys::{
    CustomDialect, Error, KeyBackend, KeyStore, ResolvedSecrets, StorageKind, catalog,
};
use runvil_providers::{ALL_PROVIDERS, Dialect, Endpoint, SecretString};
use runvil_types::{ErrorFact, ModelRole};

fn endpoint<'a>(settings: &'a ResolvedSecrets, id: &str) -> &'a Endpoint {
    settings
        .endpoints
        .iter()
        .find(|item| item.id() == id)
        .unwrap_or_else(|| panic!("missing endpoint {id}"))
}

fn key(item: &Endpoint) -> Option<&str> {
    item.key().map(SecretString::expose_secret)
}

#[test]
fn in_memory_example() -> Result<(), Error> {
    let store = KeyStore::in_memory();
    store.set("google", "example-only")?;
    store.set_role("fast", Some("gemini/example"))?;
    let settings = store.resolve_for_run_with_env(true, |_| None)?;
    assert_eq!(settings.role_models["fast"], "gemini/example");
    let gemini = endpoint(&settings, "gemini");
    assert_eq!(gemini.provider().key_env, "GEMINI_API_KEY");
    assert_eq!(key(gemini), Some("example-only"));
    Ok(())
}

// Produced once by the unmodified Agent v1.0 encoder from the values below.
// Never regenerate this fixture with the implementation under test.
const AGENT_CONFIG: &[u8] = &[
    1, 0, 171, 134, 101, 82, 88, 134, 65, 228, 61, 80, 128, 231, 20, 235, 165, 86, 36, 230, 22,
    228, 164, 234, 149, 164, 22, 151, 192, 146, 17, 150, 28, 157, 147, 152, 164, 155, 148, 95, 129,
    153, 177, 125, 18, 147, 20, 156, 192, 18, 88, 242, 55, 80, 23, 186, 5, 88, 179, 60, 114, 46,
    134, 101, 86, 168, 141, 250, 57, 249, 201, 137, 57, 200, 25, 26, 107, 56, 99, 70, 122, 109, 45,
    0,
];

struct AgentFixture;

impl KeyBackend for AgentFixture {
    fn get_bytes(&self, account: &str) -> Result<Option<Vec<u8>>, Error> {
        Ok(match account {
            "config" => Some(AGENT_CONFIG.to_vec()),
            "RUNVIL_CUSTOM_LAB_BOX_API_KEY" => Some(b"test-key".to_vec()),
            _ => None,
        })
    }

    fn set_bytes(&self, _: &str, _: &[u8]) -> Result<(), Error> {
        panic!("reading Agent settings must not rewrite them")
    }

    fn remove(&self, _: &str) -> Result<bool, Error> {
        panic!("reading Agent settings must not remove them")
    }
}

#[test]
fn reads_agent_config_and_separate_custom_key() -> Result<(), Error> {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<KeyStore>();
    let backend: Arc<dyn KeyBackend> = Arc::new(AgentFixture);
    let store = KeyStore::with_backend(backend);
    assert_eq!(store.storage_kind(), StorageKind::Custom);
    let resolved = store.resolve_for_run_with_env(true, |_| None)?;
    assert_eq!(
        resolved.role_models,
        BTreeMap::from([
            ("small".into(), "lab-box/local".into()),
            (
                "strong".into(),
                "openrouter/anthropic/claude-sonnet-4-6".into()
            ),
        ])
    );
    assert_eq!(
        endpoint(&resolved, "gemini").base_url().url(),
        "https://models.example.test/v1beta"
    );
    let (entry, custom) = store.lookup_provider("lab-box")?;
    assert!(custom);
    assert_eq!(entry.display_name, "Lab Box");
    assert_eq!(entry.base_url, "https://lab.example.test/v1");
    let lab = endpoint(&resolved, &entry.id);
    assert_eq!(lab.provider().display_name, entry.display_name);
    assert_eq!(lab.provider().key_env, entry.key_env);
    assert_eq!(lab.dialect(), Dialect::OpenAi);
    assert_eq!(lab.base_url().url(), entry.base_url);
    assert_eq!(key(lab), Some("test-key"));
    Ok(())
}

#[derive(Default)]
struct TestBackend {
    reads: AtomicUsize,
    fail_next_write: AtomicBool,
    entries: Mutex<BTreeMap<String, Vec<u8>>>,
}

impl TestBackend {
    fn entries(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Vec<u8>>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl KeyBackend for TestBackend {
    fn get_bytes(&self, account: &str) -> Result<Option<Vec<u8>>, Error> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        Ok(self.entries().get(account).cloned())
    }

    fn set_bytes(&self, account: &str, value: &[u8]) -> Result<(), Error> {
        if self.fail_next_write.swap(false, Ordering::Relaxed) {
            return Err(Error::setup(
                "test_write",
                "could not write the test account",
            ));
        }
        self.entries().insert(account.into(), value.to_vec());
        Ok(())
    }

    fn remove(&self, account: &str) -> Result<bool, Error> {
        Ok(self.entries().remove(account).is_some())
    }
}

#[test]
fn disabling_storage_keeps_environment_credentials_and_all_model_routes() -> Result<(), Error> {
    let backend = Arc::new(TestBackend::default());
    let store = KeyStore::with_backend(backend.clone());
    let read_env = |name: &str| match name {
        "GEMINI_BASE_URL" => Some(" https://ENV.test/v1/ ".into()),
        "GEMINI_API_KEY" => Some("env-test-only".into()),
        "RUNPOD_BASE_URL" => Some("https://worker.test/v1".into()),
        _ => None,
    };
    let resolved = store.resolve_for_run_with_env(false, read_env)?;
    let configured = store.endpoints_with_env(false, read_env)?;
    assert_eq!(backend.reads.load(Ordering::Relaxed), 0);
    assert_eq!(resolved.endpoints.len(), ALL_PROVIDERS.len() + 2);
    for provider in ALL_PROVIDERS.iter() {
        let route = endpoint(&resolved, &provider.name);
        assert!(Arc::ptr_eq(route.provider(), provider));
        if route.id() != "gemini" {
            assert!(route.key().is_none());
            assert_eq!(route.base_url(), &provider.base_url);
        }
    }
    let gemini = endpoint(&resolved, "gemini");
    assert_eq!(configured, std::slice::from_ref(gemini));
    assert_eq!(key(gemini), Some("env-test-only"));
    assert_eq!(gemini.base_url().url(), "https://env.test/v1");
    assert_ne!(gemini.base_url(), &gemini.provider().base_url);
    for id in ["unsloth", "runpod"] {
        let item = endpoint(&resolved, id);
        let entry = runvil_keys::find_provider(id)?;
        assert_eq!(item.provider().display_name, entry.display_name);
        assert_eq!(item.provider().base_url.url(), entry.base_url);
        assert_eq!(item.dialect(), Dialect::OpenAi);
        assert!(item.key().is_none());
    }
    assert_eq!(
        endpoint(&resolved, "runpod").base_url().url(),
        "https://worker.test/v1"
    );
    assert!(resolved.role_models.is_empty());
    assert!(resolved.gateway_url.is_none());
    Ok(())
}

#[test]
fn configured_routes_require_a_key_or_an_explicit_loopback_url() -> Result<(), Error> {
    let store = KeyStore::in_memory();
    assert!(store.endpoints_with_env(true, |_| None)?.is_empty());
    store.set("brave", "search-only")?;
    store.set("gateway", "gateway-only")?;
    store.set("runpod", "worker-only")?;
    store.set_base_url("openai", Some("http://localhost:1234/v1"))?;
    store.upsert_custom_endpoint("lab", "Lab", "http://[::1]/", Dialect::Gemini, None)?;
    store.upsert_custom_endpoint(
        "cloud",
        "Cloud",
        "https://cloud.test",
        Dialect::OpenAi,
        None,
    )?;
    let read_env =
        |name: &str| (name == "UNSLOTH_BASE_URL").then(|| "http://127.0.0.1:9999/v1".into());
    let items = store.endpoints_with_env(true, read_env)?;
    assert_eq!(
        items.iter().map(Endpoint::id).collect::<Vec<_>>(),
        ["openai", "unsloth", "runpod", "lab"]
    );
    assert_eq!(key(&items[2]), Some("worker-only"));
    assert_eq!(items[3].dialect(), Dialect::Gemini);
    let resolved = store.resolve_for_run_with_env(true, read_env)?;
    assert!(endpoint(&resolved, "cloud").key().is_none());
    assert!(
        resolved
            .endpoints
            .iter()
            .all(|item| !matches!(item.id(), "brave" | "gateway"))
    );
    Ok(())
}

#[test]
fn saved_loopback_default_is_explicit_until_cleared() -> Result<(), Error> {
    let backend = Arc::new(TestBackend::default());
    let open = || KeyStore::with_backend(backend.clone());
    let local = runvil_keys::find_provider("unsloth")?;
    for clear in [None, Some(" \t ")] {
        let store = open();
        assert!(store.endpoints_with_env(true, |_| None)?.is_empty());
        store.set_base_url("unsloth-desktop", Some(&format!(" {}/ ", local.base_url)))?;
        let reopened = open();
        let configured = reopened.endpoints_with_env(true, |_| None)?;
        assert_eq!(configured.len(), 1);
        assert_eq!(configured[0].id(), local.id);
        assert!(configured[0].key().is_none());
        reopened.set_base_url("unsloth", clear)?;
        assert!(open().endpoints_with_env(true, |_| None)?.is_empty());
    }
    Ok(())
}

#[test]
fn saved_gateway_default_is_explicit_until_cleared() -> Result<(), Error> {
    let backend = Arc::new(TestBackend::default());
    let open = || KeyStore::with_backend(backend.clone());
    let gateway = runvil_keys::find_provider("gateway")?;
    for clear in [None, Some(" ")] {
        open().set_base_url("gateway", Some(&gateway.base_url))?;
        let run = open().resolve_for_run_with_env(true, |_| None)?;
        assert_eq!(run.gateway_url.as_deref(), Some(gateway.base_url.as_str()));
        open().set_base_url("gateway", clear)?;
        assert!(
            open()
                .resolve_for_run_with_env(true, |_| None)?
                .gateway_url
                .is_none()
        );
    }
    Ok(())
}

#[test]
fn model_conversion_requires_model_kind_and_a_direct_probe() -> Result<(), Error> {
    for id in ["brave", "gateway"] {
        let mut service = runvil_keys::find_provider(id)?.clone();
        let mut model = runvil_keys::find_provider("gemini")?.clone();
        std::mem::swap(&mut service.probe, &mut model.probe);
        for entry in [model, service] {
            let err = entry.model_provider().unwrap_err();
            assert_eq!(err.facts[&ErrorFact::Reason], "invalid_provider");
        }
    }
    Ok(())
}

#[test]
fn settings_fold_each_canonical_model_role() -> Result<(), Error> {
    assert_eq!(
        runvil_keys::VALID_ROLES,
        ModelRole::ALL.map(ModelRole::as_str)
    );
    let store = KeyStore::in_memory();
    for name in runvil_keys::VALID_ROLES {
        store.set_role(&format!(" {} ", name.to_ascii_uppercase()), Some("lab/m"))?;
        assert_eq!(store.roles()?[name], "lab/m");
    }
    Ok(())
}

#[test]
fn reset_damaged_settings_keeps_independent_accounts() -> Result<(), Error> {
    let backend = Arc::new(TestBackend::default());
    let store = KeyStore::with_backend(backend.clone());
    store.set("gemini", "synthetic-model")?;
    let lab = store.upsert_custom_endpoint(
        "lab",
        "Lab",
        "https://lab.test",
        Dialect::OpenAi,
        Some("synthetic-custom"),
    )?;
    backend.set_bytes("config", &[1, 0, 7])?;
    let err = store.set_role("strong", Some("lab/m")).unwrap_err();
    assert_eq!(err.facts[&ErrorFact::Reason], "config_decode");
    let reads = backend.reads.load(Ordering::Relaxed);
    assert!(store.reset_settings()?);
    assert!(!store.reset_settings()?);
    assert_eq!(backend.reads.load(Ordering::Relaxed), reads);
    let reopened = KeyStore::with_backend(backend.clone());
    assert!(reopened.roles()?.is_empty());
    assert!(reopened.lookup_provider("lab").is_err());
    assert!(
        backend
            .get_bytes("GEMINI_API_KEY")?
            .is_some_and(|key| key == b"synthetic-model")
    );
    assert!(
        backend
            .get_bytes(&lab.key_env)?
            .is_some_and(|key| key == b"synthetic-custom")
    );
    reopened.set_role("strong", Some("gemini/m"))?;
    assert_eq!(reopened.roles()?["strong"], "gemini/m");
    Ok(())
}

#[test]
fn removing_custom_definition_can_retry_after_key_deletion() -> Result<(), Error> {
    let backend = Arc::new(TestBackend::default());
    let store = KeyStore::with_backend(backend.clone());
    store.set_role("strong", Some("gemini/m"))?;
    let lab = store.upsert_custom_endpoint(
        "lab",
        "Lab",
        "https://lab.test",
        Dialect::OpenAi,
        Some("synthetic-custom"),
    )?;
    for clear in [None, Some(" ")] {
        store.set_base_url("lab", clear)?;
        assert_eq!(store.lookup_provider("lab")?.0, lab);
    }
    backend.fail_next_write.store(true, Ordering::Relaxed);
    assert!(store.remove("lab").is_err());
    assert!(backend.get_bytes(&lab.key_env)?.is_none());
    assert!(store.remove("lab")?);
    let err = store.remove("lab").unwrap_err();
    assert_eq!(err.facts[&ErrorFact::Reason], "unknown_provider");
    assert!(!store.remove("gemini")?);
    Ok(())
}

#[test]
fn resolving_reads_each_input_once_and_skips_shadowed_keys() -> Result<(), Error> {
    let backend = Arc::new(TestBackend::default());
    let store = KeyStore::with_backend(backend.clone());
    store.upsert_custom_endpoint(
        "lab",
        "My Lab",
        "https://lab.test",
        Dialect::Anthropic,
        Some("stored"),
    )?;
    store.set_base_url("gemini", Some("https://stored.test"))?;
    backend.reads.store(0, Ordering::Relaxed);
    let seen = RefCell::new(BTreeSet::new());
    let resolved = store.resolve_for_run_with_env(true, |name| {
        assert!(
            seen.borrow_mut().insert(name.to_owned()),
            "duplicate {name}"
        );
        match name {
            "GEMINI_API_KEY" | "RUNVIL_CUSTOM_LAB_API_KEY" => Some("env-only".into()),
            "GEMINI_BASE_URL" | "RUNVIL_CUSTOM_LAB_BASE_URL" => {
                Some("https://override.test".into())
            }
            _ => None,
        }
    })?;
    // One config read, one custom provider and two shadowed credentials.
    assert_eq!(backend.reads.load(Ordering::Relaxed), catalog().len());
    for id in ["gemini", "lab"] {
        let route = endpoint(&resolved, id);
        assert_eq!(route.base_url().url(), "https://override.test");
        assert_eq!(key(route), Some("env-only"));
    }
    let lab = endpoint(&resolved, "lab");
    assert_eq!(lab.provider().display_name, "My Lab");
    assert_eq!(lab.provider().base_url.url(), "https://lab.test");
    assert_eq!(lab.dialect(), Dialect::Anthropic);
    Ok(())
}

#[test]
fn rejected_environment_urls_preserve_the_reason_and_redact_input() {
    let store = KeyStore::in_memory();
    let env = |name: &str| match name {
        "OPENAI_BASE_URL" => Some("https://example.test?key=synthetic-secret".into()),
        "GEMINI_API_KEY" => Some("other-provider".into()),
        _ => None,
    };
    let error = store.endpoints_with_env(false, env).unwrap_err();
    assert_eq!(error.facts[&ErrorFact::Reason], "invalid_url");
    assert!(!format!("{error:?} {error}").contains("synthetic-secret"));

    let run = store.resolve_for_run_with_env(false, env).unwrap();
    assert_eq!(run.invalid_endpoint_urls, ["openai"]);
    assert!(!run.endpoints.iter().any(|ep| ep.id() == "openai"));
    assert_eq!(key(endpoint(&run, "gemini")), Some("other-provider"));
    assert!(!format!("{run:?}").contains("synthetic-secret"));
}

#[test]
fn a_failed_save_can_be_cleared_and_reapplied() -> Result<(), Error> {
    let backend = Arc::new(TestBackend::default());
    let store = KeyStore::with_backend(backend.clone());
    store.set("google", "old-key")?;
    store.set_base_url("gemini", Some("https://old.test/v1"))?;
    backend.fail_next_write.store(true, Ordering::Relaxed);
    let err = store.set("google", "secret-replacement").unwrap_err();
    assert!(!format!("{err:?}").contains("secret-replacement"));
    assert!(store.remove("gemini")?);
    assert!(!store.remove("gemini")?);
    assert_eq!(store.set("GEMINI_API_KEY", "new-key")?, StorageKind::Custom);
    let reopened = KeyStore::with_backend(backend);
    let resolved = reopened.resolve_for_run_with_env(true, |_| None)?;
    let gemini = endpoint(&resolved, "gemini");
    assert_eq!(key(gemini), Some("new-key"));
    assert_eq!(gemini.base_url().url(), "https://old.test/v1");
    reopened.set_base_url("google", None)?;
    let cleared = reopened.resolve_for_run_with_env(true, |_| None)?;
    let gemini = endpoint(&cleared, "gemini");
    assert_eq!(gemini.base_url(), &gemini.provider().base_url);
    assert_eq!(key(gemini), Some("new-key"));
    Ok(())
}

#[test]
fn vault_reopens_with_roles_and_independent_credentials() -> Result<(), Error> {
    let dir = tempfile::Builder::new()
        .prefix(&format!("vault_reopens-{}-0", std::process::id()))
        .rand_bytes(0)
        .tempdir()
        .expect("isolated vault directory");
    let store = KeyStore::open_vault_only(dir.path().to_owned());
    store.set("brave", "brave-test-only")?;
    store.set("gateway", "gateway-test-only")?;
    store.set_base_url("gateway", Some("http://127.0.0.1:8189/test"))?;
    store.set("gemini", "  stored-test-only\r\n")?;
    store.upsert_custom_endpoint(
        "lab",
        "Lab",
        "https://lab.test/v1",
        CustomDialect::Anthropic,
        Some("custom-test-only"),
    )?;
    store.set_role("Strong", Some("lab/example"))?;
    store.set_role("fast", Some("gemini/example"))?;
    drop(store);

    let store = KeyStore::open_vault_only(dir.path().to_owned());
    let stored = store.resolve_for_run_with_env(true, |_| None)?;
    assert_eq!(stored.brave_key.as_deref(), Some("brave-test-only"));
    assert_eq!(stored.gateway_key.as_deref(), Some("gateway-test-only"));
    assert_eq!(
        stored.gateway_url.as_deref(),
        Some("http://127.0.0.1:8189/test")
    );
    assert_eq!(stored.role_models["strong"], "lab/example");
    assert_eq!(key(endpoint(&stored, "gemini")), Some("stored-test-only"));
    assert_eq!(key(endpoint(&stored, "lab")), Some("custom-test-only"));
    assert!(!format!("{store:?} {stored:?}").contains("test-only"));

    let overridden = store.resolve_for_run_with_env(true, |name| match name {
        "GEMINI_API_KEY"
        | "BRAVE_API_KEY"
        | "RUNVIL_GATEWAY_API_KEY"
        | "RUNVIL_CUSTOM_LAB_API_KEY" => Some("environment-test-only".into()),
        "RUNVIL_GATEWAY_URL" | "RUNVIL_CUSTOM_LAB_BASE_URL" => Some("https://override.test".into()),
        _ => None,
    })?;
    assert!(overridden.brave_key.is_none() && overridden.gateway_key.is_none());
    assert_eq!(
        key(endpoint(&overridden, "gemini")),
        Some("environment-test-only")
    );
    let lab = endpoint(&overridden, "lab");
    assert_eq!(key(lab), Some("environment-test-only"));
    assert_eq!(lab.base_url().url(), "https://override.test");
    assert_eq!(
        overridden.gateway_url.as_deref(),
        Some("https://override.test")
    );
    assert!(!format!("{overridden:?}").contains("test-only"));

    store.set_role("strong", None)?;
    assert!(store.remove("lab")?);
    assert!(store.lookup_provider("lab").is_err());
    assert_eq!(
        store.roles()?,
        BTreeMap::from([("fast".into(), "gemini/example".into())])
    );
    assert!(!dir.path().join("endpoints.toml").exists());
    Ok(())
}
