//! Public API compatibility with the original Agent credential store.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use host_keys::{CredentialSource, KeyBackend, KeyStore, ResolvedSecrets, StorageKind, catalog};
use host_providers::{ALL_PROVIDERS, Dialect, Endpoint};
use runvil_types::{Error, ErrorFact, SecretString};
use serde_json::json;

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
    store.set_default_model(Some("gemini/example"))?;
    let settings = store.resolver().with_environment(|_| None).resolve()?;
    assert_eq!(settings.default_model.as_deref(), Some("gemini/example"));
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
    let resolved = store.resolver().with_environment(|_| None).resolve()?;
    // Legacy v1.0 fixture only had `small` and `strong` roles, no `default`.
    assert_eq!(resolved.default_model, None);
    assert_eq!(store.default_model()?, None);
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
    let resolved = store
        .resolver()
        .environment_only()
        .with_environment(read_env)
        .resolve()?;
    let configured = store
        .resolver()
        .environment_only()
        .with_environment(read_env)
        .endpoints()?;
    assert_eq!(backend.reads.load(Ordering::Relaxed), 0);
    assert_eq!(resolved.endpoints.len(), ALL_PROVIDERS.len() + 3);
    let responses = endpoint(&resolved, "openai-responses");
    assert_eq!(responses.dialect(), Dialect::OpenAiResponses);
    assert!(responses.key().is_none());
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
        let entry = host_keys::find_provider(id)?;
        assert_eq!(item.provider().display_name, entry.display_name);
        assert_eq!(item.provider().base_url.url(), entry.base_url);
        assert_eq!(item.dialect(), Dialect::OpenAi);
        assert!(item.key().is_none());
    }
    assert_eq!(
        endpoint(&resolved, "runpod").base_url().url(),
        "https://worker.test/v1"
    );
    assert!(resolved.default_model.is_none());
    Ok(())
}

#[test]
fn hub_downloads_allow_anonymous_access_and_never_become_model_routes() -> Result<(), Error> {
    let store = KeyStore::in_memory();
    let public = store
        .resolver()
        .environment_only()
        .with_environment(|_| None)
        .resolve()?
        .huggingface()
        .cloned()
        .unwrap();
    assert_eq!(public.base_url.url(), "https://huggingface.co");
    assert_eq!(public.source, CredentialSource::Unset);
    assert!(public.token.is_none());

    let env = |name: &str| match name {
        "HF_ENDPOINT" => Some(" https://mirror.test/hub/ ".into()),
        "HF_TOKEN" => Some("hf_test_environment".into()),
        _ => None,
    };
    let resolved = store
        .resolver()
        .environment_only()
        .with_environment(env)
        .resolve()?;
    let hub = resolved.huggingface().unwrap();
    assert_eq!(hub.base_url.url(), "https://mirror.test/hub");
    assert_eq!(hub.source, CredentialSource::Env);
    assert_eq!(
        hub.token.as_ref().unwrap().expose_secret(),
        "hf_test_environment"
    );
    let brave = resolved.brave().unwrap();
    assert!(brave.key.is_none());
    assert_eq!(brave.source, CredentialSource::Unset);
    assert!(resolved.endpoints.iter().all(|e| e.id() != "huggingface"));
    assert!(
        store
            .resolver()
            .with_environment(env)
            .endpoints()?
            .is_empty()
    );
    let debug = format!("{resolved:?} {hub:?}");
    assert!(!debug.contains("hf_test_environment"));
    assert!(!debug.contains("mirror.test"));
    Ok(())
}

#[test]
fn hub_token_is_bound_to_the_saved_root_across_vault_reopen_and_reset() -> Result<(), Error> {
    let dir = tempfile::tempdir().unwrap();
    let open = || KeyStore::open_vault_only(dir.path().to_owned());
    let store = open();
    store.set_base_url("HF", Some("https://mirror.test/hub/"))?;
    store.set("HF_TOKEN", "hf_test_stored")?;
    let store = open();
    let resolve = || {
        store
            .resolver()
            .with_environment(|_| None)
            .resolve()
            .unwrap()
            .huggingface
            .unwrap()
    };
    assert_eq!(resolve().base_url.url(), "https://mirror.test/hub");
    assert_eq!(resolve().source, CredentialSource::Vault);
    assert_eq!(resolve().token.unwrap().expose_secret(), "hf_test_stored");
    let isolated = store
        .resolver()
        .environment_only()
        .with_environment(|_| None)
        .resolve()?
        .huggingface
        .unwrap();
    assert_eq!(isolated.base_url.url(), "https://huggingface.co");
    assert!(isolated.token.is_none());
    let override_root = store
        .resolver()
        .with_environment(|name| (name == "HF_ENDPOINT").then(|| "https://other.test/".into()))
        .resolve()?
        .huggingface
        .unwrap();
    assert_eq!(override_root.base_url.url(), "https://other.test");
    assert!(override_root.token.is_none());
    let mirror = store
        .resolver()
        .with_environment(|name| (name == "HF_TOKEN").then(|| "hf_unrelated_env".into()))
        .resolve()?
        .huggingface
        .unwrap();
    assert_eq!(mirror.source, CredentialSource::Vault);
    assert_eq!(mirror.token.unwrap().expose_secret(), "hf_test_stored");
    store.reset_settings()?;
    assert!(resolve().token.is_none());
    store.set_base_url("huggingface", Some("https://mirror.test/hub"))?;
    assert_eq!(resolve().source, CredentialSource::Vault);
    assert!(store.remove("hugging-face")?);
    assert!(!store.remove("hf")?);
    let no_saved_token = store
        .resolver()
        .with_environment(|name| (name == "HF_TOKEN").then(|| "hf_unrelated_env".into()))
        .resolve()?
        .huggingface
        .unwrap();
    assert!(no_saved_token.token.is_none());
    assert_eq!(resolve().base_url.url(), "https://mirror.test/hub");
    assert!(resolve().token.is_none());
    Ok(())
}

#[test]
fn invalid_hub_override_never_falls_back_to_the_default() -> Result<(), Error> {
    let store = KeyStore::in_memory();
    store.set("hf", "hf_test_saved")?;
    let bad = "https://user:secret@mirror.test";
    assert!(store.set_base_url("hf", Some(bad)).is_err());
    assert!(
        store
            .set_base_url("hf", Some("http://mirror.test"))
            .is_err()
    );
    let insecure = store
        .resolver()
        .with_environment(|name| match name {
            "HF_ENDPOINT" => Some("http://mirror.test".into()),
            "HF_TOKEN" => Some("hf_test_environment".into()),
            _ => None,
        })
        .resolve()?;
    assert!(insecure.huggingface.is_none());
    assert_eq!(insecure.invalid_endpoint_urls, ["huggingface"]);
    let resolved = store
        .resolver()
        .with_environment(|name| (name == "HF_ENDPOINT").then(|| bad.to_owned()))
        .resolve()?;
    assert!(resolved.huggingface.is_none());
    assert_eq!(resolved.invalid_endpoint_urls, ["huggingface"]);
    assert!(endpoint(&resolved, "gemini").key().is_none());
    Ok(())
}

#[test]
fn configured_routes_require_a_key_or_an_explicit_loopback_url() -> Result<(), Error> {
    let store = KeyStore::in_memory();
    assert!(
        store
            .resolver()
            .with_environment(|_| None)
            .endpoints()?
            .is_empty()
    );
    store.set("brave", "search-only")?;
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
    let items = store.resolver().with_environment(read_env).endpoints()?;
    assert_eq!(
        items.iter().map(Endpoint::id).collect::<Vec<_>>(),
        ["openai", "openai-responses", "unsloth", "runpod", "lab"]
    );
    assert_eq!(items[1].base_url(), items[0].base_url());
    assert_eq!(key(&items[3]), Some("worker-only"));
    assert_eq!(items[4].dialect(), Dialect::Gemini);
    let resolved = store.resolver().with_environment(read_env).resolve()?;
    assert!(endpoint(&resolved, "cloud").key().is_none());
    assert!(resolved.endpoints.iter().all(|item| item.id() != "brave"));
    Ok(())
}

#[test]
fn saved_loopback_default_is_explicit_until_cleared() -> Result<(), Error> {
    let backend = Arc::new(TestBackend::default());
    let open = || KeyStore::with_backend(backend.clone());
    let local = host_keys::find_provider("unsloth")?;
    for clear in [None, Some(" \t ")] {
        let store = open();
        assert!(
            store
                .resolver()
                .with_environment(|_| None)
                .endpoints()?
                .is_empty()
        );
        store.set_base_url("unsloth-desktop", Some(&format!(" {}/ ", local.base_url)))?;
        let reopened = open();
        let configured = reopened.resolver().with_environment(|_| None).endpoints()?;
        assert_eq!(configured.len(), 1);
        assert_eq!(configured[0].id(), local.id);
        assert!(configured[0].key().is_none());
        reopened.set_base_url("unsloth", clear)?;
        assert!(
            open()
                .resolver()
                .with_environment(|_| None)
                .endpoints()?
                .is_empty()
        );
    }
    Ok(())
}

#[test]
fn model_conversion_requires_model_kind_and_a_direct_probe() -> Result<(), Error> {
    let mut service = host_keys::find_provider("brave")?.clone();
    let mut model = host_keys::find_provider("gemini")?.clone();
    std::mem::swap(&mut service.probe, &mut model.probe);
    for entry in [model, service] {
        let err = entry.model_provider().unwrap_err();
        assert_eq!(err.facts[&ErrorFact::Reason], "invalid_provider");
    }
    Ok(())
}

const V1_0_DICT: &[u8] = br#"{"urls":{},"custom":[{"id":"","display_name":"","base_url":"https://","dialect":"openai"},{"dialect":"anthropic"},{"dialect":"gemini"}],"roles":{"default":"","strong":"","small":"","fast":"","creative":""}}"http://127.0.0.1:8888/v1""http://127.0.0.1:8189/v1""https://api.runpod.ai/v2/""/openai/v1""https://api.anthropic.com/v1""https://api.openai.com/v1""https://generativelanguage.googleapis.com/v1beta""https://openrouter.ai/api/v1""https://api.x.ai/v1""https://api.deepseek.com/v1""https://api.groq.com/openai/v1""https://api.mistral.ai/v1""https://dashscope-intl.aliyuncs.com/compatible-mode/v1""https://api.moonshot.ai/v1""anthropic/claude-opus-4-6""anthropic/claude-sonnet-4-6""anthropic/claude-haiku-4-5""openai/gpt-5""openai/o3""gemini/gemini-2.5-pro""gemini/gemini-2.5-flash""openrouter/anthropic/""openrouter/google/""openrouter/deepseek/""unsloth/""runpod/""groq/""deepseek/deepseek-""xai/grok-""qwen/qwen""moonshot/kimi-""#;

fn encode_v1_0_json(json: &[u8]) -> Result<Vec<u8>, Error> {
    use flate2::{Compress, Compression, FlushCompress, Status};

    let err = |msg: &'static str| Error::setup("test_codec", msg);
    let mut compressor = Compress::new(Compression::best(), false);
    compressor
        .set_dictionary(V1_0_DICT)
        .map_err(|_| err("dictionary failed"))?;
    let mut blob = vec![1_u8, 0];
    let mut input = json;
    loop {
        blob.reserve(1024);
        let before_in = compressor.total_in();
        let flush = if input.is_empty() {
            FlushCompress::Finish
        } else {
            FlushCompress::None
        };
        let status = compressor
            .compress_vec(input, &mut blob, flush)
            .map_err(|_| err("compress failed"))?;
        if status == Status::StreamEnd {
            return Ok(blob);
        }
        let read = usize::try_from(compressor.total_in() - before_in)
            .map_err(|_| err("input length overflow"))?;
        input = &input[read..];
    }
}

fn decode_v1_0_json(blob: &[u8]) -> Result<serde_json::Value, Error> {
    use flate2::{Decompress, FlushDecompress, Status};

    let err = |msg: &'static str| Error::setup("test_codec", msg);
    let mut input = blob
        .strip_prefix(&[1, 0])
        .ok_or_else(|| err("missing v1.0 header"))?;
    let mut decoder = Decompress::new(false);
    decoder
        .set_dictionary(V1_0_DICT)
        .map_err(|_| err("dictionary failed"))?;
    let mut out = Vec::new();
    let mut chunk = [0_u8; 1024];
    loop {
        let before_in = decoder.total_in();
        let before_out = decoder.total_out();
        let flush = if input.is_empty() {
            FlushDecompress::Finish
        } else {
            FlushDecompress::None
        };
        let status = decoder
            .decompress(input, &mut chunk, flush)
            .map_err(|_| err("decompress failed"))?;
        let read =
            usize::try_from(decoder.total_in() - before_in).map_err(|_| err("read overflow"))?;
        let written =
            usize::try_from(decoder.total_out() - before_out).map_err(|_| err("write overflow"))?;
        input = &input[read..];
        out.extend_from_slice(&chunk[..written]);
        if status == Status::StreamEnd {
            break;
        }
    }
    serde_json::from_slice(&out).map_err(|_| err("invalid json"))
}

#[test]
fn default_model_validates_clears_and_migrates_legacy_v1_0_roles() -> Result<(), Error> {
    let backend = Arc::new(TestBackend::default());
    let legacy = json!({
        "urls": { "gemini": "https://proxy.example.test/v1beta" },
        "custom": [],
        "roles": {
            "default": "anthropic/claude-sonnet-4-6",
            "strong": "anthropic/claude-opus-4-6",
            "fast": "gemini/gemini-2.5-flash"
        }
    });
    backend.set_bytes(
        "config",
        &encode_v1_0_json(&serde_json::to_vec(&legacy).unwrap())?,
    )?;
    let store = KeyStore::with_backend(backend.clone());

    // Decoding a legacy v1.0 blob reads `default` cleanly without touching storage.
    assert_eq!(
        store.default_model()?.as_deref(),
        Some("anthropic/claude-sonnet-4-6")
    );
    let resolved = store.resolver().with_environment(|_| None).resolve()?;
    assert_eq!(
        resolved.default_model.as_deref(),
        Some("anthropic/claude-sonnet-4-6")
    );
    assert_eq!(
        endpoint(&resolved, "gemini").base_url().url(),
        "https://proxy.example.test/v1beta"
    );

    // Invalid control-character edits fail without altering stored settings.
    let err = store.set_default_model(Some("bad\nmodel")).unwrap_err();
    assert_eq!(err.facts[&ErrorFact::Reason], "invalid_role");
    assert_eq!(
        store.default_model()?.as_deref(),
        Some("anthropic/claude-sonnet-4-6")
    );

    // Saving a new default trims whitespace, preserves URL overrides, and drops
    // legacy non-default role keys (`strong`, `fast`).
    assert_eq!(
        store.set_default_model(Some("  openai/gpt-5  "))?,
        Some(StorageKind::Custom)
    );
    assert_eq!(store.default_model()?.as_deref(), Some("openai/gpt-5"));
    let updated_json = decode_v1_0_json(&backend.get_bytes("config")?.unwrap())?;
    assert_eq!(updated_json["roles"], json!({ "default": "openai/gpt-5" }));
    assert_eq!(
        updated_json["urls"]["gemini"],
        "https://proxy.example.test/v1beta"
    );

    // Clearing the default model with a blank slug or `None` leaves `roles` empty;
    // removing the last setting deletes the `config` account.
    store.set_default_model(Some("   "))?;
    assert_eq!(store.default_model()?, None);
    store.set_base_url("gemini", None)?;
    assert!(backend.get_bytes("config")?.is_none());

    // Clearing a legacy blob containing only non-default keys also deletes `config`.
    let only_legacy = json!({
        "urls": {},
        "custom": [],
        "roles": { "strong": "anthropic/claude-opus-4-6", "fast": "gemini/gemini-2.5-flash" }
    });
    backend.set_bytes(
        "config",
        &encode_v1_0_json(&serde_json::to_vec(&only_legacy).unwrap())?,
    )?;
    assert_eq!(store.default_model()?, None);
    assert_eq!(store.set_default_model(None)?, None);
    assert!(backend.get_bytes("config")?.is_none());
    Ok(())
}

#[test]
fn reset_damaged_settings_keeps_independent_accounts() -> Result<(), Error> {
    let backend = Arc::new(TestBackend::default());
    let store = KeyStore::with_backend(backend.clone());
    store.set("gemini", "synthetic-model")?;
    let lab = store
        .upsert_custom_endpoint(
            "lab",
            "Lab",
            "https://lab.test",
            Dialect::OpenAi,
            Some("synthetic-custom"),
        )?
        .entry;
    backend.set_bytes("config", &[1, 0, 7])?;
    let err = store.set_default_model(Some("lab/m")).unwrap_err();
    assert_eq!(err.facts[&ErrorFact::Reason], "config_decode");
    let reads = backend.reads.load(Ordering::Relaxed);
    assert!(store.reset_settings()?);
    assert!(!store.reset_settings()?);
    assert_eq!(backend.reads.load(Ordering::Relaxed), reads);
    let reopened = KeyStore::with_backend(backend.clone());
    assert!(reopened.default_model()?.is_none());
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
    reopened.set_default_model(Some("gemini/m"))?;
    assert_eq!(reopened.default_model()?.as_deref(), Some("gemini/m"));
    Ok(())
}

#[test]
fn removing_custom_definition_can_retry_after_key_deletion() -> Result<(), Error> {
    let backend = Arc::new(TestBackend::default());
    let store = KeyStore::with_backend(backend.clone());
    store.set_default_model(Some("gemini/m"))?;
    let lab = store
        .upsert_custom_endpoint(
            "lab",
            "Lab",
            "https://lab.test",
            Dialect::OpenAi,
            Some("synthetic-custom"),
        )?
        .entry;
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
    let resolved = store
        .resolver()
        .with_environment(|name| {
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
        })
        .resolve()?;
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
    let error = store
        .resolver()
        .environment_only()
        .with_environment(env)
        .endpoints()
        .unwrap_err();
    assert_eq!(error.facts[&ErrorFact::Reason], "invalid_url");
    assert!(!format!("{error:?} {error}").contains("synthetic-secret"));

    let run = store
        .resolver()
        .environment_only()
        .with_environment(env)
        .resolve()
        .unwrap();
    assert_eq!(run.invalid_endpoint_urls, ["openai", "openai-responses"]);
    assert!(run.endpoint_error("openai").is_some());
    assert!(run.endpoint_error("openai-responses").is_some());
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
    let resolved = reopened.resolver().with_environment(|_| None).resolve()?;
    let gemini = endpoint(&resolved, "gemini");
    assert_eq!(key(gemini), Some("new-key"));
    assert_eq!(gemini.base_url().url(), "https://old.test/v1");
    reopened.set_base_url("google", None)?;
    let cleared = reopened.resolver().with_environment(|_| None).resolve()?;
    let gemini = endpoint(&cleared, "gemini");
    assert_eq!(gemini.base_url(), &gemini.provider().base_url);
    assert_eq!(key(gemini), Some("new-key"));
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    RejectRemoval,
    RejectWrite,
    UncertainBeforeCommit,
    UncertainAfterCommit,
}

struct FailAccountWrite {
    inner: Arc<TestBackend>,
    account: String,
    fault: Fault,
}

impl TestBackend {
    fn failing(self: &Arc<Self>, account: &str, fault: Fault) -> KeyStore {
        KeyStore::with_backend(Arc::new(FailAccountWrite {
            inner: self.clone(),
            account: account.to_owned(),
            fault,
        }))
    }
}

impl KeyBackend for FailAccountWrite {
    fn get_bytes(&self, account: &str) -> Result<Option<Vec<u8>>, Error> {
        self.inner.get_bytes(account)
    }

    fn set_bytes(&self, account: &str, value: &[u8]) -> Result<(), Error> {
        if account != self.account || self.fault == Fault::RejectRemoval {
            return self.inner.set_bytes(account, value);
        }
        if self.fault == Fault::RejectWrite {
            return Err(Error::setup("test_write", "account write refused"));
        }
        if self.fault == Fault::UncertainAfterCommit {
            self.inner.set_bytes(account, value)?;
        }
        Err(Error::setup(
            "write_outcome_uncertain",
            "test write interrupted",
        ))
    }

    fn remove(&self, account: &str) -> Result<bool, Error> {
        if account == self.account && self.fault == Fault::RejectRemoval {
            return Err(Error::setup("test_remove", "account removal refused"));
        }
        self.inner.remove(account)
    }
}

#[test]
fn upsert_reports_definition_saved_when_key_write_fails() -> Result<(), Error> {
    let backend = Arc::new(TestBackend::default());
    let store = backend.failing("RUNVIL_CUSTOM_LAB_API_KEY", Fault::RejectWrite);
    let err = store
        .upsert_custom_endpoint(
            "lab",
            "Lab",
            "https://lab.test/v1",
            Dialect::OpenAi,
            Some("synthetic-key"),
        )
        .unwrap_err();
    assert_eq!(err.facts[&ErrorFact::Reason], "endpoint_saved_key_failed");
    assert!(err.message.contains("retry saving the API key"));
    // Reopening confirms the definition was saved while the key was absent.
    let reopened = KeyStore::with_backend(backend);
    assert!(reopened.provider("lab")?.is_custom());
    assert!(saved_service(&reopened, "lab")?.key.is_none());
    Ok(())
}

fn saved_service(store: &KeyStore, id: &str) -> Result<host_keys::ServiceEndpoint, Error> {
    store
        .resolver()
        .with_environment(|_| None)
        .resolve_provider(&store.provider(id)?)
}

#[test]
fn paired_edits_validate_both_fields_before_touching_either_account() -> Result<(), Error> {
    let backend = Arc::new(TestBackend::default());
    let store = KeyStore::with_backend(backend.clone());
    let hub = store.provider("hf")?;
    assert_eq!(
        hub.set_key_and_base_url("  synthetic-token\n", " https://MIRROR.test/hub/ ")?,
        (Some(StorageKind::Custom), StorageKind::Custom)
    );
    let before = backend.entries().clone();
    for (secret, url, reason) in [
        ("private\ninput", "https://other.test", "invalid_secret"),
        ("private", "http://other.test", "invalid_url"),
        ("private", "https://private@other.test", "invalid_url"),
    ] {
        let err = hub.set_key_and_base_url(secret, url).unwrap_err();
        assert_eq!(err.facts[&ErrorFact::Reason], reason);
        assert!(!format!("{err:?} {err}").contains("private"));
        assert_eq!(*backend.entries(), before);
    }
    let saved = saved_service(&store, "hf")?;
    assert_eq!(saved.base_url.url(), "https://mirror.test/hub");
    assert_eq!(saved.key.unwrap().expose_secret(), "synthetic-token");
    assert_eq!(
        hub.set_key_and_base_url("synthetic-default", "  ")?,
        (None, StorageKind::Custom)
    );
    let saved = saved_service(&store, "hf")?;
    assert_eq!(saved.base_url.url(), hub.entry().base_url);
    assert_eq!(saved.key.unwrap().expose_secret(), "synthetic-default");
    hub.set_base_url(Some("https://other.test"))?;
    assert!(saved_service(&store, "hf")?.saved_for_other_url);
    Ok(())
}

#[test]
fn failed_replacement_never_pairs_a_new_destination_with_the_old_key() -> Result<(), Error> {
    let old = "https://old.test/v1";
    let new = "https://new.test/v1";
    for (id, upsert) in [
        ("openai", false),
        ("brave", false),
        ("hf", false),
        ("lab", false),
        ("lab", true),
    ] {
        for fault in [
            Fault::RejectWrite,
            Fault::UncertainBeforeCommit,
            Fault::UncertainAfterCommit,
        ] {
            let backend = Arc::new(TestBackend::default());
            let open = || KeyStore::with_backend(backend.clone());
            if id == "lab" {
                open().upsert_custom_endpoint(id, "Lab", old, Dialect::OpenAi, Some("old-key"))?;
            } else {
                open().provider(id)?.set_key_and_base_url("old-key", old)?;
            }
            let failed = backend.failing(&open().provider(id)?.entry().key_env, fault);
            let err = if upsert {
                failed
                    .upsert_custom_endpoint(id, "Lab", new, Dialect::OpenAi, Some("new-key"))
                    .unwrap_err()
            } else {
                failed
                    .provider(id)?
                    .set_key_and_base_url("new-key", new)
                    .unwrap_err()
            };
            let reason = if fault == Fault::RejectWrite {
                "endpoint_saved_key_failed"
            } else {
                "write_outcome_uncertain"
            };
            assert_eq!(err.facts[&ErrorFact::Reason], reason);
            assert!(!format!("{err:?} {err}").contains("-key"));
            let reopened = open();
            let saved = saved_service(&reopened, id)?;
            assert_eq!(saved.base_url.url(), new);
            let committed = fault == Fault::UncertainAfterCommit;
            assert_eq!(
                saved.key.as_ref().map(SecretString::expose_secret),
                committed.then_some("new-key")
            );
            assert_eq!(saved.saved_for_other_url, id == "hf" && !committed);
            if !committed {
                reopened.provider(id)?.set_key("retry-key")?;
                let retried = saved_service(&open(), id)?;
                assert_eq!(retried.base_url.url(), new);
                assert_eq!(retried.key.unwrap().expose_secret(), "retry-key");
            }
        }
    }
    Ok(())
}

#[test]
fn changed_destination_requires_removal_before_publishing_settings() -> Result<(), Error> {
    let backend = Arc::new(TestBackend::default());
    let open = || KeyStore::with_backend(backend.clone());
    let old = "https://old.test";
    let new = "https://new.test";
    open()
        .provider("google")?
        .set_key_and_base_url("old-key", old)?;
    let blocked = backend.failing("GEMINI_API_KEY", Fault::RejectRemoval);
    let err = blocked
        .provider("google")?
        .set_key_and_base_url("new-key", new)
        .unwrap_err();
    assert_eq!(err.facts[&ErrorFact::Reason], "test_remove");
    let saved = saved_service(&open(), "gemini")?;
    assert_eq!(saved.base_url.url(), old);
    assert_eq!(saved.key.unwrap().expose_secret(), "old-key");

    // Rotating a key at the same normalized URL needs no prior removal.
    let refused = backend.failing("GEMINI_API_KEY", Fault::RejectWrite);
    assert!(
        refused
            .provider("gemini")?
            .set_key_and_base_url("new-key", "https://OLD.test/")
            .is_err()
    );
    assert_eq!(
        saved_service(&open(), "gemini")?
            .key
            .unwrap()
            .expose_secret(),
        "old-key"
    );

    for fault in [Fault::RejectWrite, Fault::UncertainAfterCommit] {
        let failed = backend.failing("config", fault);
        let err = failed
            .provider("gemini")?
            .set_key_and_base_url("new-key", new)
            .unwrap_err();
        assert!(err.message.contains("previous key removed"));
        let saved = saved_service(&open(), "gemini")?;
        assert!(saved.key.is_none());
        if fault == Fault::RejectWrite {
            assert_eq!(err.facts[&ErrorFact::Reason], "test_write");
            assert_eq!(saved.base_url.url(), old);
        } else {
            assert_eq!(err.facts[&ErrorFact::Reason], "write_outcome_uncertain");
            assert_eq!(saved.base_url.url(), new);
        }
        open()
            .provider("gemini")?
            .set_key_and_base_url("retry-key", old)?;
    }
    Ok(())
}

#[test]
fn vault_reopens_with_default_model_and_independent_credentials() -> Result<(), Error> {
    let dir = tempfile::Builder::new()
        .prefix(&format!("vault_reopens-{}-0", std::process::id()))
        .rand_bytes(0)
        .tempdir()
        .expect("isolated vault directory");
    let store = KeyStore::open_vault_only(dir.path().to_owned());
    store.set("brave", "brave-test-only")?;
    store.set("gemini", "  stored-test-only\r\n")?;
    store.upsert_custom_endpoint(
        "lab",
        "Lab",
        "https://lab.test/v1",
        Dialect::Anthropic,
        Some("custom-test-only"),
    )?;
    store.set_default_model(Some("lab/example"))?;
    drop(store);

    let store = KeyStore::open_vault_only(dir.path().to_owned());
    let stored = store.resolver().with_environment(|_| None).resolve()?;
    let brave = stored.brave().unwrap();
    assert_eq!(
        brave.key.as_ref().map(SecretString::expose_secret),
        Some("brave-test-only")
    );
    assert_eq!(brave.source, CredentialSource::Vault);
    assert_eq!(brave.base_url.url(), "https://api.search.brave.com/res/v1");
    assert_eq!(stored.default_model.as_deref(), Some("lab/example"));
    assert_eq!(key(endpoint(&stored, "gemini")), Some("stored-test-only"));
    assert_eq!(key(endpoint(&stored, "lab")), Some("custom-test-only"));
    assert!(!format!("{store:?} {stored:?}").contains("test-only"));

    let overridden = store
        .resolver()
        .with_environment(|name| match name {
            "GEMINI_API_KEY" | "BRAVE_API_KEY" | "RUNVIL_CUSTOM_LAB_API_KEY" => {
                Some("environment-test-only".into())
            }
            "BRAVE_SEARCH_BASE_URL" => Some("https://brave-proxy.test/res/v1/".into()),
            "RUNVIL_CUSTOM_LAB_BASE_URL" => Some("https://override.test".into()),
            _ => None,
        })
        .resolve()?;
    let brave_env = overridden.brave().unwrap();
    assert_eq!(
        brave_env.key.as_ref().map(SecretString::expose_secret),
        Some("environment-test-only")
    );
    assert_eq!(brave_env.source, CredentialSource::Env);
    assert_eq!(brave_env.base_url.url(), "https://brave-proxy.test/res/v1");
    assert_eq!(
        key(endpoint(&overridden, "gemini")),
        Some("environment-test-only")
    );
    let lab = endpoint(&overridden, "lab");
    assert_eq!(key(lab), Some("environment-test-only"));
    assert_eq!(lab.base_url().url(), "https://override.test");
    assert!(!format!("{overridden:?}").contains("test-only"));

    store.set_default_model(None)?;
    assert!(store.remove("lab")?);
    assert!(store.lookup_provider("lab").is_err());
    assert_eq!(store.default_model()?, None);
    assert!(!dir.path().join("endpoints.toml").exists());
    Ok(())
}

struct PausedReadBackend {
    inner: TestBackend,
    pause_first_config_read: AtomicBool,
    first_read_entered: std::sync::mpsc::SyncSender<()>,
    release_first_read: Mutex<std::sync::mpsc::Receiver<()>>,
    config_reads: AtomicUsize,
}

impl KeyBackend for PausedReadBackend {
    fn get_bytes(&self, account: &str) -> Result<Option<Vec<u8>>, Error> {
        if account == "config" {
            self.config_reads.fetch_add(1, Ordering::SeqCst);
            if self.pause_first_config_read.swap(false, Ordering::SeqCst) {
                let _ = self.first_read_entered.send(());
                if self
                    .release_first_read
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .is_err()
                {
                    return Err(Error::setup(
                        "test_sync",
                        "timed out waiting to release paused config read",
                    ));
                }
            }
        }
        self.inner.get_bytes(account)
    }

    fn set_bytes(&self, account: &str, value: &[u8]) -> Result<(), Error> {
        self.inner.set_bytes(account, value)
    }

    fn remove(&self, account: &str) -> Result<bool, Error> {
        self.inner.remove(account)
    }
}

#[test]
fn concurrent_clone_edits_preserve_both_changes_and_recover_from_failure() -> Result<(), Error> {
    let run_pair = |first: fn(&KeyStore) -> Result<Option<StorageKind>, Error>,
                    second: fn(&KeyStore) -> Result<Option<StorageKind>, Error>|
     -> Result<KeyStore, Error> {
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let backend = Arc::new(PausedReadBackend {
            inner: TestBackend::default(),
            pause_first_config_read: AtomicBool::new(true),
            first_read_entered: entered_tx,
            release_first_read: Mutex::new(release_rx),
            config_reads: AtomicUsize::new(0),
        });
        let store = KeyStore::with_backend(Arc::clone(&backend) as Arc<dyn KeyBackend>);
        let s1 = store.clone();
        let s2 = store.clone();
        let t1 = std::thread::spawn(move || first(&s1));
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("first edit reads config");
        let t2 = std::thread::spawn(move || second(&s2));
        // With the shared lock held by t1, t2 must wait before reading config.
        std::thread::sleep(std::time::Duration::from_millis(25));
        let reads_before_release = backend.config_reads.load(Ordering::SeqCst);
        let _ = release_tx.send(());
        t1.join().expect("first thread")?;
        t2.join().expect("second thread")?;
        assert_eq!(reads_before_release, 1);
        Ok(store)
    };

    // Two concurrent URL overrides both survive.
    let urls_store = run_pair(
        |s| s.set_base_url("gemini", Some("https://gemini-proxy.test/v1beta")),
        |s| s.set_base_url("openai", Some("https://openai-proxy.test/v1")),
    )?;
    let (gemini, _) = urls_store.lookup_provider("gemini")?;
    let (openai, _) = urls_store.lookup_provider("openai")?;
    assert_eq!(
        urls_store.effective_base_url(&gemini)?,
        "https://gemini-proxy.test/v1beta"
    );
    assert_eq!(
        urls_store.effective_base_url(&openai)?,
        "https://openai-proxy.test/v1"
    );

    // Concurrent URL override and default model edit both survive.
    let mixed_store = run_pair(
        |s| s.set_base_url("gemini", Some("https://proxy.test/v1beta")),
        |s| s.set_default_model(Some("gemini/flash")),
    )?;
    assert_eq!(
        mixed_store.default_model()?.as_deref(),
        Some("gemini/flash")
    );
    let (gemini, _) = mixed_store.lookup_provider("gemini")?;
    assert_eq!(
        mixed_store.effective_base_url(&gemini)?,
        "https://proxy.test/v1beta"
    );

    // Clearing the last setting takes the lock only once (no deadlock).
    mixed_store.set_default_model(None)?;
    mixed_store.set_base_url("gemini", None)?;
    assert!(mixed_store.default_model()?.is_none());

    // A failed write releases the lock so a subsequent edit proceeds.
    let backend = Arc::new(TestBackend::default());
    let store = KeyStore::with_backend(backend.clone());
    backend.fail_next_write.store(true, Ordering::Relaxed);
    assert!(store.set_default_model(Some("gemini/flash")).is_err());
    store.set_default_model(Some("gemini/pro"))?;
    assert_eq!(store.default_model()?.as_deref(), Some("gemini/pro"));
    Ok(())
}

#[test]
fn concurrent_vault_key_and_settings_writes_preserve_all_entries() -> Result<(), Error> {
    let dir = tempfile::Builder::new()
        .prefix(&format!("concurrent_vault-{}-0", std::process::id()))
        .rand_bytes(0)
        .tempdir()
        .expect("isolated vault directory");
    let store = KeyStore::open_vault_only(dir.path().to_owned());
    let s1 = store.clone();
    let s2 = store.clone();
    let s3 = store.clone();
    let t1 = std::thread::spawn(move || {
        s1.provider("gemini")?
            .set_key_and_base_url("gem-key", "https://gem.test/v1")
    });
    let t2 = std::thread::spawn(move || s2.set("openai", "oai-key"));
    let t3 = std::thread::spawn(move || s3.set_default_model(Some("gemini/flash")));
    t1.join().expect("t1")?;
    t2.join().expect("t2")?;
    t3.join().expect("t3")?;
    drop(store);

    let reopened = KeyStore::open_vault_only(dir.path().to_owned());
    let resolved = reopened.resolver().with_environment(|_| None).resolve()?;
    assert_eq!(key(endpoint(&resolved, "gemini")), Some("gem-key"));
    assert_eq!(
        endpoint(&resolved, "gemini").base_url().url(),
        "https://gem.test/v1"
    );
    assert_eq!(key(endpoint(&resolved, "openai")), Some("oai-key"));
    assert_eq!(resolved.default_model.as_deref(), Some("gemini/flash"));
    Ok(())
}

#[test]
fn resolve_provider_reads_only_one_provider_and_keeps_errors_local() -> Result<(), Error> {
    let backend = Arc::new(TestBackend::default());
    let store = KeyStore::with_backend(backend.clone());
    let brave = store.provider("brave")?;
    brave.set_base_url(Some("https://brave.saved/res/v1"))?;
    brave.set_key("brave-saved")?;
    backend.reads.store(0, Ordering::Relaxed);

    let resolved = store
        .resolver()
        .with_environment(|_| None)
        .resolve_provider(&brave)?;
    assert_eq!(resolved.base_url.url(), "https://brave.saved/res/v1");
    assert_eq!(
        resolved.key.as_ref().map(SecretString::expose_secret),
        Some("brave-saved")
    );
    assert_eq!(resolved.source, CredentialSource::Custom);
    // Exactly two reads: config and Brave's key.
    assert_eq!(backend.reads.load(Ordering::Relaxed), 2);

    // Invalid Brave URL keeps Gemini usable in full resolution and fails provider lookup directly.
    let bad_brave = |name: &str| match name {
        "BRAVE_SEARCH_BASE_URL" => Some("ftp://bad.test".into()),
        "GEMINI_API_KEY" => Some("gem-env".into()),
        _ => None,
    };
    let err = store
        .resolver()
        .with_environment(bad_brave)
        .resolve_provider(&brave)
        .unwrap_err();
    assert_eq!(err.facts[&ErrorFact::Reason], "invalid_url");
    let run = store.resolver().with_environment(bad_brave).resolve()?;
    assert!(run.brave().is_none());
    assert!(run.brave_key_configured());
    assert!(run.invalid_endpoint_urls.contains(&"brave".to_owned()));
    assert!(run.endpoint_error("brave").is_some());
    assert_eq!(key(endpoint(&run, "gemini")), Some("gem-env"));

    // Invalid Brave URL reports key presence for env keys, false when unset, and zero reads in env-only mode.
    backend.reads.store(0, Ordering::Relaxed);
    let env_bad_with_key = store
        .resolver()
        .environment_only()
        .with_environment(|name| match name {
            "BRAVE_SEARCH_BASE_URL" => Some("ftp://bad.test".into()),
            "BRAVE_API_KEY" => Some("brave\nmalformed".into()),
            "GEMINI_API_KEY" => Some("gem-env".into()),
            _ => None,
        })
        .resolve()?;
    assert_eq!(backend.reads.load(Ordering::Relaxed), 0);
    assert!(env_bad_with_key.brave().is_none());
    assert!(env_bad_with_key.brave_key_configured());
    assert!(env_bad_with_key.endpoint_error("brave").is_some());
    assert_eq!(key(endpoint(&env_bad_with_key, "gemini")), Some("gem-env"));

    let no_key_store = KeyStore::with_backend(Arc::new(TestBackend::default()));
    let no_key_bad = no_key_store
        .resolver()
        .with_environment(bad_brave)
        .resolve()?;
    assert!(no_key_bad.brave().is_none());
    assert!(!no_key_bad.brave_key_configured());
    assert!(no_key_bad.endpoint_error("brave").is_some());
    assert_eq!(key(endpoint(&no_key_bad, "gemini")), Some("gem-env"));

    backend.reads.store(0, Ordering::Relaxed);
    let env_only_no_key = store
        .resolver()
        .environment_only()
        .with_environment(bad_brave)
        .resolve()?;
    assert_eq!(backend.reads.load(Ordering::Relaxed), 0);
    assert!(!env_only_no_key.brave_key_configured());
    assert!(env_only_no_key.endpoint_error("brave").is_some());

    // Environment-only single provider lookup never reads storage.
    backend.reads.store(0, Ordering::Relaxed);
    let env_only = store
        .resolver()
        .environment_only()
        .with_environment(|name| (name == "BRAVE_API_KEY").then(|| "brave-env".into()))
        .resolve_provider(&brave)?;
    assert_eq!(backend.reads.load(Ordering::Relaxed), 0);
    assert_eq!(
        env_only.key.as_ref().map(SecretString::expose_secret),
        Some("brave-env")
    );
    assert_eq!(
        env_only.base_url.url(),
        "https://api.search.brave.com/res/v1"
    );
    Ok(())
}

#[test]
fn model_sources_preserve_explicit_loopback_and_isolate_errors() -> Result<(), Error> {
    use host_keys::ModelSourceState;
    fn state_of<'a>(sources: &'a [host_keys::ModelSource], id: &str) -> &'a ModelSourceState {
        &sources.iter().find(|s| s.entry.id == id).unwrap().state
    }

    let backend = Arc::new(TestBackend::default());
    let store = KeyStore::with_backend(backend.clone());
    let local = host_keys::find_provider("unsloth")?;
    let unsloth = store.provider("unsloth")?;

    // Before saving the suggested default, Unsloth is unconfigured.
    assert!(
        store
            .resolver()
            .with_environment(|_| None)
            .model_endpoint(&unsloth)?
            .is_none()
    );
    let initial_sources = store
        .resolver()
        .with_environment(|_| None)
        .model_sources()?;
    assert!(matches!(
        state_of(&initial_sources, "unsloth"),
        ModelSourceState::Unconfigured
    ));

    // Saving the exact catalog default enables discovery across reopen.
    unsloth.set_base_url(Some(&local.base_url))?;
    let reopened = KeyStore::with_backend(backend.clone());
    let unsloth_reopened = reopened.provider("unsloth")?;
    let ready = reopened
        .resolver()
        .with_environment(|_| None)
        .model_endpoint(&unsloth_reopened)?;
    assert_eq!(ready.unwrap().base_url().url(), local.base_url);

    // Filtered single-provider lookup skips unrelated credentials.
    backend.reads.store(0, Ordering::Relaxed);
    let _ = reopened
        .resolver()
        .with_environment(|_| None)
        .model_endpoint(&unsloth_reopened)?;
    assert_eq!(backend.reads.load(Ordering::Relaxed), 2);

    // Unrelated invalid OpenAI URL leaves Unsloth ready and marks both OpenAI routes invalid.
    let bad_openai = |name: &str| match name {
        "OPENAI_BASE_URL" => Some("ftp://bad.example".into()),
        "BRAVE_API_KEY" => Some("ignored-by-model-sources".into()),
        _ => None,
    };
    let sources = reopened
        .resolver()
        .with_environment(bad_openai)
        .model_sources()?;
    assert!(matches!(
        state_of(&sources, "unsloth"),
        ModelSourceState::Ready(_)
    ));
    assert!(matches!(
        state_of(&sources, "openai"),
        ModelSourceState::Invalid(_)
    ));
    let run = reopened.resolver().with_environment(bad_openai).resolve()?;
    assert_eq!(run.invalid_endpoint_urls, ["openai", "openai-responses"]);
    assert!(run.endpoint_error("openai").is_some());
    assert!(run.endpoint_error("openai-responses").is_some());
    assert!(matches!(
        state_of(run.model_sources(), "unsloth"),
        ModelSourceState::Ready(_)
    ));

    // Clearing restores unconfigured; an identical env override enables discovery again.
    unsloth_reopened.set_base_url(None)?;
    assert!(
        reopened
            .resolver()
            .with_environment(|_| None)
            .model_endpoint(&unsloth_reopened)?
            .is_none()
    );
    let env_unsloth = reopened
        .resolver()
        .with_environment(|name| (name == "UNSLOTH_BASE_URL").then(|| local.base_url.clone()))
        .model_endpoint(&unsloth_reopened)?;
    assert_eq!(env_unsloth.unwrap().base_url().url(), local.base_url);

    // OpenAI appears once in model_sources while resolve().endpoints holds both routes.
    let openai_env = |name: &str| (name == "OPENAI_API_KEY").then(|| "oai-env".into());
    let run_oai = reopened.resolver().with_environment(openai_env).resolve()?;
    assert_eq!(
        run_oai
            .model_sources()
            .iter()
            .filter(|s| s.entry.id == "openai")
            .count(),
        1
    );
    assert!(run_oai.endpoints.iter().any(|e| e.id() == "openai"));
    assert!(
        run_oai
            .endpoints
            .iter()
            .any(|e| e.id() == "openai-responses")
    );

    // Non-model providers are rejected by model_endpoint.
    let brave = reopened.provider("brave")?;
    assert!(reopened.resolver().model_endpoint(&brave).is_err());

    // An invalid model key stays attached to that provider in model_sources.
    let bad_key = |name: &str| match name {
        "ANTHROPIC_API_KEY" => Some("invalid\nprivate-marker".into()),
        "OPENAI_API_KEY" => Some("oai-env".into()),
        _ => None,
    };
    let sources = reopened
        .resolver()
        .with_environment(bad_key)
        .model_sources()?;
    match state_of(&sources, "anthropic") {
        ModelSourceState::Invalid(err) => {
            assert!(err.message.contains("control characters"));
            assert!(!format!("{err:?} {err}").contains("private-marker"));
        }
        other => panic!("expected Invalid for bad key, got {other:?}"),
    }
    assert!(matches!(
        state_of(&sources, "openai"),
        ModelSourceState::Ready(_)
    ));
    Ok(())
}

#[test]
fn mcp_limits_survive_vault_reopen_and_older_clients_until_cleared() -> Result<(), Error> {
    use host_keys::{McpEnv, McpServerInput};

    let dir = tempfile::Builder::new()
        .prefix(&format!("mcp_limits-{}-0", std::process::id()))
        .rand_bytes(0)
        .tempdir()
        .unwrap();
    let open = || KeyStore::open_vault_only(dir.path().to_owned());
    let env = McpEnv::empty();
    let store = open();
    store.set_default_model(Some("gemini/example"))?;
    let mut draft = json!({
        "transport": "remote", "url": "https://example.test/mcp/",
        "headers": [{"key":"Authorization","value":"Bearer private-test-token"}]
    });
    let parse = |draft: &serde_json::Value| {
        serde_json::from_value::<McpServerInput>(draft.clone()).unwrap()
    };
    let initial = store.add_mcp_server_with("api", &parse(&draft), &env)?;
    assert!(json!(initial.status.spec).get("limits").is_none());
    let mut explicit_empty = initial.status.spec;
    explicit_empty.limits = Some(host_keys::McpServerLimits::default());
    assert!(json!(explicit_empty).get("limits").is_none());

    draft["headers"][0]["value"] = serde_json::Value::Null;
    let old_client = parse(&draft);
    let limits = json!({
        "startupTimeout": 1, "callTimeout": 86_400, "maxConcurrentCalls": 65_535,
        "queueCapacity": 0, "maxResultBytes": 16_777_216
    });
    draft["limits"] = limits.clone();
    let saved = store.mcp_server("api")?.update_with(&parse(&draft), &env)?;
    assert_eq!(saved.secrets_storage, None);
    assert!(!saved.status.saved_for_other_target);
    assert_eq!(json!(saved.status)["spec"]["limits"], limits);
    drop(store);

    let reopened = open();
    let server = reopened.mcp_server("api")?;
    let status = server.status_with(&env)?;
    assert_eq!(status.spec, saved.status.spec);
    assert!(!json!(status).to_string().contains("private-test-token"));
    let resolved = reopened.resolve_mcp_servers_with(&env)?.pop().unwrap();
    assert!(!format!("{status:?} {resolved:?}").contains("private-test-token"));
    assert_eq!(resolved.limits, status.spec.limits);
    assert_eq!(resolved.secret_values().len(), 1);
    let mut expected = limits;
    expected["url"] = draft["url"].clone();
    expected["headers"] = json!({"Authorization":"Bearer private-test-token"});
    assert_eq!(resolved.to_json(), expected);

    server.set_enabled(false)?;
    let retained = server.update_with(&old_client, &env)?;
    assert!(!retained.status.spec.enabled);
    assert_eq!(retained.status.spec.limits, status.spec.limits);
    server.set_enabled(true)?;
    draft["limits"] = json!({"callTimeout": 1});
    let replaced = server.update_with(&parse(&draft), &env)?;
    assert_eq!(json!(replaced.status.spec)["limits"], draft["limits"]);
    draft["limits"] = json!({});
    server.update_with(&parse(&draft), &env)?;
    let cleared = open().mcp_server("api")?;
    assert!(
        json!(cleared.status_with(&env)?.spec)
            .get("limits")
            .is_none()
    );
    assert_eq!(
        cleared.resolve_with(&env)?.unwrap().to_json(),
        json!({
            "url": "https://example.test/mcp/", "headers": {"Authorization":"Bearer private-test-token"}
        })
    );
    assert_eq!(reopened.default_model()?.as_deref(), Some("gemini/example"));
    Ok(())
}

#[test]
fn mcp_limits_reject_bad_shapes_and_ranges_before_writes_and_on_load() -> Result<(), Error> {
    use host_keys::{McpEnv, McpServerInput, McpServerSpec};

    let backend = Arc::new(TestBackend::default());
    let store = KeyStore::with_backend(backend.clone());
    let env = McpEnv::empty();
    let mut draft = json!({
        "transport":"remote", "url":"https://example.test/mcp",
        "headers":[{"key":"X-Key","value":"private-test-token"}]
    });
    store.add_mcp_server_with("api", &serde_json::from_value(draft.clone()).unwrap(), &env)?;
    let server = store.mcp_server("api")?;
    let original = backend.entries().clone();
    draft["headers"][0]["value"] = json!("private-replacement-token");
    backend.fail_next_write.store(true, Ordering::Relaxed);
    for limits in [
        json!(null),
        json!([]),
        json!({"callTimeout":null}),
        json!({"startupTimeout":true}),
        json!({"maxResultBytes":"private-test-token"}),
        json!({"maxConcurrentCalls":2.0}),
        json!({"callTimeout":1.5}),
        json!({"maxConcurrentCalls":1,"queueCapacity":-1}),
        json!({"private-test-token":1}),
        json!({"call_timeout":42}),
    ] {
        draft["limits"] = limits;
        let err = serde_json::from_value::<McpServerInput>(draft.clone()).unwrap_err();
        assert!(!format!("{err} {err:?}").contains("private-"));
        assert!(serde_json::from_value::<McpServerSpec>(draft.clone()).is_err());
    }
    for limits in [
        json!({"startupTimeout":0}),
        json!({"startupTimeout":86401}),
        json!({"callTimeout":0}),
        json!({"callTimeout":86401}),
        json!({"maxConcurrentCalls":0}),
        json!({"maxConcurrentCalls":65536}),
        json!({"queueCapacity":0}),
        json!({"maxConcurrentCalls":1,"queueCapacity":65536}),
        json!({"maxResultBytes":0}),
        json!({"maxResultBytes":16_777_217}),
    ] {
        draft["limits"] = limits;
        let input = serde_json::from_value::<McpServerInput>(draft.clone()).unwrap();
        let err = server.update_with(&input, &env).unwrap_err();
        assert_eq!(err.facts[&ErrorFact::Reason], "invalid_mcp_limits");
        assert!(!format!("{input:?} {err} {err:?}").contains("private-"));
        assert!(serde_json::from_value::<McpServerSpec>(draft.clone()).is_err());
    }
    assert!(backend.fail_next_write.load(Ordering::Relaxed));
    assert_eq!(*backend.entries(), original);
    Ok(())
}

#[test]
fn mcp_config_usage_tracks_compressed_blob_and_ignores_secret_edits() -> Result<(), Error> {
    use host_keys::{McpEnv, McpKeyValue, McpServerInput, McpTargetInput};

    let backend = Arc::new(TestBackend::default());
    let store = KeyStore::with_backend(backend.clone());
    assert_eq!(store.config_usage()?.used_bytes, 0);
    assert_eq!(store.config_usage()?.limit_bytes, 2560);

    let env = McpEnv::empty();
    let saved_add = store.add_mcp_server_with(
        "github",
        &McpServerInput {
            enabled: None,
            limits: None,
            target: McpTargetInput::Remote {
                url: "https://example.test/mcp/".into(),
                headers: vec![McpKeyValue {
                    key: "Authorization".into(),
                    value: Some("Bearer first-token".into()),
                }],
            },
        },
        &env,
    )?;
    assert_eq!(saved_add.secrets_storage, Some(StorageKind::Custom));
    assert!(!format!("{:?}", saved_add.status).contains("•"));
    let usage_after_add = store.config_usage()?;
    let raw_len = backend.get_bytes("config")?.unwrap().len();
    assert_eq!(usage_after_add.used_bytes, raw_len);
    assert!(usage_after_add.used_bytes > 0);

    // Updating only the secret value leaves the compressed config blob unchanged.
    store.mcp_server("github")?.update_with(
        &McpServerInput {
            enabled: None,
            limits: None,
            target: McpTargetInput::Remote {
                url: "https://example.test/mcp/".into(),
                headers: vec![McpKeyValue {
                    key: "Authorization".into(),
                    value: Some("Bearer much-longer-replacement-secret-value-123456".into()),
                }],
            },
        },
        &env,
    )?;
    assert_eq!(store.config_usage()?.used_bytes, raw_len);

    store.mcp_server("github")?.remove()?;
    assert_eq!(store.config_usage()?.used_bytes, 0);
    Ok(())
}

#[test]
fn mcp_validation_rejects_bad_names_reserved_headers_duplicates_and_redacts_values() {
    use host_keys::{McpEnv, McpKeyValue, McpServerInput, McpTargetInput};

    let store = KeyStore::in_memory();
    let env = McpEnv::empty();
    let remote = |url: &str, headers: Vec<McpKeyValue>| McpServerInput {
        enabled: None,
        limits: None,
        target: McpTargetInput::Remote {
            url: url.into(),
            headers,
        },
    };
    for bad_name in ["", " ", "bad\nname", &"a".repeat(257)] {
        assert!(
            store
                .add_mcp_server_with(bad_name, &remote("https://ok.test/mcp", vec![]), &env)
                .is_err()
        );
    }
    for reserved in ["accept", "Mcp-Method", "MCP-NAME", "Mcp-Session-Id", "host"] {
        let err = store
            .add_mcp_server_with(
                "srv",
                &remote(
                    "https://ok.test/mcp",
                    vec![McpKeyValue {
                        key: reserved.into(),
                        value: Some("secret-marker".into()),
                    }],
                ),
                &env,
            )
            .unwrap_err();
        assert!(!format!("{err} {err:?}").contains("secret-marker"));
    }
    // Duplicate header names are rejected before converting to a map.
    let dup = store
        .add_mcp_server_with(
            "srv",
            &remote(
                "https://ok.test/mcp",
                vec![
                    McpKeyValue {
                        key: "Authorization".into(),
                        value: Some("Bearer one".into()),
                    },
                    McpKeyValue {
                        key: "authorization".into(),
                        value: Some("Bearer two".into()),
                    },
                ],
            ),
            &env,
        )
        .unwrap_err();
    assert!(dup.message.contains("duplicate"));

    for bad_url in [
        "ftp://ok.test/mcp",
        "https://user:secret-marker@ok.test/mcp",
        "https://user:secret-marker@${env:HOST}/mcp",
        "https://ok.test/mcp#secret-marker",
        "https://${env:BAD-NAME}/mcp",
    ] {
        let err = store
            .add_mcp_server_with("srv", &remote(bad_url, vec![]), &env)
            .unwrap_err();
        assert!(!format!("{err} {err:?}").contains("secret-marker"));
    }
    let bad_env = store
        .add_mcp_server_with(
            "local",
            &McpServerInput {
                enabled: None,
                limits: None,
                target: McpTargetInput::Local {
                    command: "tool".into(),
                    args: vec![],
                    cwd: None,
                    env: vec![McpKeyValue {
                        key: "BAD=KEY".into(),
                        value: Some("secret-marker".into()),
                    }],
                },
            },
            &env,
        )
        .unwrap_err();
    assert!(!format!("{bad_env} {bad_env:?}").contains("secret-marker"));
}

#[test]
fn mcp_destination_binding_trailing_slash_and_env_changes_protect_secrets() -> Result<(), Error> {
    use host_keys::{McpEnv, McpKeyValue, McpServerInput, McpTargetInput, ResolvedMcpTarget};

    let dir = tempfile::tempdir().unwrap();
    let store = KeyStore::open_vault_only(dir.path().to_owned());
    let env_a = McpEnv::empty().with_env(|k| (k == "MCP_HOST").then(|| "a.example.test".into()));
    let env_b = McpEnv::empty().with_env(|k| (k == "MCP_HOST").then(|| "b.example.test".into()));

    let input = |url: &str, val: Option<&str>| McpServerInput {
        enabled: None,
        limits: None,
        target: McpTargetInput::Remote {
            url: url.into(),
            headers: vec![McpKeyValue {
                key: "Authorization".into(),
                value: val.map(str::to_owned),
            }],
        },
    };
    store.add_mcp_server_with(
        "api",
        &input("https://${env:MCP_HOST}/mcp", Some("Bearer alpha-token")),
        &env_a,
    )?;
    // Same host via env_a resolves and exposes secret.
    let resolved_a = store.resolve_mcp_servers_with(&env_a)?;
    assert_eq!(resolved_a.len(), 1);
    match &resolved_a[0].target {
        ResolvedMcpTarget::Remote { url, headers } => {
            assert_eq!(url, "https://a.example.test/mcp");
            assert_eq!(
                headers["Authorization"].expose_secret(),
                "Bearer alpha-token"
            );
        }
        ResolvedMcpTarget::Local { .. } => panic!("expected remote"),
    }
    // Changing MCP_HOST invalidates destination binding and withholds secret.
    let status_b = store.mcp_server("api")?.status_with(&env_b)?;
    assert!(status_b.saved_for_other_target);
    assert!(status_b.secret_hints.is_empty());
    let resolved_b = store.resolve_mcp_servers_with(&env_b)?;
    match &resolved_b[0].target {
        ResolvedMcpTarget::Remote { url, headers } => {
            assert_eq!(url, "https://b.example.test/mcp");
            assert!(headers.is_empty());
        }
        ResolvedMcpTarget::Local { .. } => panic!("expected remote"),
    }
    // Trailing slash difference is a distinct destination for retained headers on Test.
    assert!(
        store
            .resolve_mcp_http_draft_with(
                Some("api"),
                "https://a.example.test/mcp/",
                &[McpKeyValue {
                    key: "Authorization".into(),
                    value: None,
                }],
                &env_a,
            )
            .is_err()
    );
    let ok_draft = store.resolve_mcp_http_draft_with(
        Some("api"),
        "https://a.example.test/mcp",
        &[McpKeyValue {
            key: "authorization".into(),
            value: None,
        }],
        &env_a,
    )?;
    assert_eq!(ok_draft.url, "https://a.example.test/mcp");
    assert_eq!(
        ok_draft.headers["authorization"].expose_secret(),
        "Bearer alpha-token"
    );
    // Resetting settings and recreating the same name with no secrets never resurrects old secrets.
    store.reset_settings()?;
    assert!(
        store
            .add_mcp_server_with("api", &input("https://a.example.test/mcp", None), &env_a)
            .is_err()
    );
    store.add_mcp_server_with(
        "api",
        &McpServerInput {
            enabled: Some(true),
            limits: None,
            target: McpTargetInput::Remote {
                url: "https://a.example.test/mcp".into(),
                headers: vec![],
            },
        },
        &env_a,
    )?;
    assert!(
        store
            .mcp_server("api")?
            .status_with(&env_a)?
            .secret_hints
            .is_empty()
    );
    // Updating a server with no stored secrets cannot preserve a None header value.
    assert!(
        store
            .mcp_server("api")?
            .update_with(&input("https://a.example.test/mcp", None), &env_a)
            .is_err()
    );
    Ok(())
}

#[test]
fn mcp_disabled_servers_skip_secret_reads_and_names_stay_distinct() -> Result<(), Error> {
    use host_keys::{McpEnv, McpKeyValue, McpServerInput, McpTargetInput};

    let backend = Arc::new(TestBackend::default());
    let store = KeyStore::with_backend(backend.clone());
    let env = McpEnv::empty();
    for name in ["my-server", "my_server"] {
        store.add_mcp_server_with(
            name,
            &McpServerInput {
                enabled: Some(true),
                limits: None,
                target: McpTargetInput::Remote {
                    url: format!("https://{name}.example.test/mcp"),
                    headers: vec![McpKeyValue {
                        key: "X-Key".into(),
                        value: Some(format!("val-{name}")),
                    }],
                },
            },
            &env,
        )?;
    }
    assert!(
        store
            .add_mcp_server_with(
                "my-server",
                &McpServerInput {
                    enabled: None,
                    limits: None,
                    target: McpTargetInput::Remote {
                        url: "https://dup.test/mcp".into(),
                        headers: vec![],
                    },
                },
                &env,
            )
            .is_err()
    );
    store.mcp_server("my-server")?.set_enabled(false)?;
    backend.reads.store(0, Ordering::Relaxed);
    let resolved = store.resolve_mcp_servers_with(&env)?;
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].name, "my_server");
    // Exactly 2 reads: config and my_server's secret account (disabled my-server skipped).
    assert_eq!(backend.reads.load(Ordering::Relaxed), 2);
    Ok(())
}

#[test]
fn mcp_local_path_resolution_partial_failure_and_http_warning() -> Result<(), Error> {
    use host_keys::{
        McpEnv, McpKeyValue, McpServerInput, McpServerLimits, McpTargetInput, check_mcp_target,
    };

    let dir = tempfile::tempdir().unwrap();
    let exe_name = if cfg!(windows) { "tool.exe" } else { "tool" };
    let exe_path = dir.path().join(exe_name);
    std::fs::write(&exe_path, b"binary").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&exe_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let env = McpEnv::empty()
        .with_path(Some(dir.path().as_os_str().to_owned()))
        .with_current_dir(Some(dir.path().to_owned()));

    let ok_check = check_mcp_target(
        &McpTargetInput::Local {
            command: exe_name.into(),
            args: vec!["--flag".into()],
            cwd: None,
            env: vec![],
        },
        &env,
    );
    assert!(ok_check.error.is_none());

    let missing_check = check_mcp_target(
        &McpTargetInput::Local {
            command: "does-not-exist".into(),
            args: vec![],
            cwd: None,
            env: vec![],
        },
        &env,
    );
    assert!(missing_check.error.is_some());

    let http_warn = check_mcp_target(
        &McpTargetInput::Remote {
            url: "http://remote.example.test/mcp".into(),
            headers: vec![],
        },
        &env,
    );
    assert!(http_warn.error.is_none());
    assert_eq!(http_warn.warnings.len(), 1);

    let loopback_ok = check_mcp_target(
        &McpTargetInput::Remote {
            url: "http://127.0.0.1:8080/mcp".into(),
            headers: vec![],
        },
        &env,
    );
    assert!(loopback_ok.warnings.is_empty());

    // Partial save failure reports mcp_saved_secrets_failed when config commits but secret fails.
    let backend = Arc::new(TestBackend::default());
    let server_name = "failing-local";
    let account = {
        let s = KeyStore::with_backend(backend.clone());
        // Write once with healthy backend, then force failure on secret account update.
        let healthy = s.add_mcp_server_with(
            server_name,
            &McpServerInput {
                enabled: Some(true),
                limits: Some(McpServerLimits {
                    startup_timeout: Some(86_400),
                    call_timeout: Some(1),
                    max_concurrent_calls: Some(1),
                    queue_capacity: Some(65_535),
                    max_result_bytes: Some(1),
                }),
                target: McpTargetInput::Local {
                    command: exe_name.into(),
                    args: vec!["--a".into()],
                    cwd: None,
                    env: vec![McpKeyValue {
                        key: "TOK".into(),
                        value: Some("old-tok".into()),
                    }],
                },
            },
            &env,
        )?;
        assert_eq!(healthy.status.secret_hints.len(), 1);
        let local = s.mcp_server(server_name)?.resolve_with(&env)?.unwrap();
        assert!(!format!("{local:?}").contains("old-tok"));
        assert_eq!(
            local.to_json(),
            json!({
                "command": exe_path.canonicalize().unwrap(), "cwd": dir.path().canonicalize().unwrap(),
                "args": ["--a"], "env": {"TOK":"old-tok"},
                "startupTimeout":86400, "callTimeout":1, "maxConcurrentCalls":1,
                "queueCapacity":65535, "maxResultBytes":1
            })
        );
        let keys: Vec<String> = backend
            .entries()
            .keys()
            .filter(|k| k.starts_with("mcp:"))
            .cloned()
            .collect();
        keys[0].clone()
    };
    let failing = backend.failing(&account, Fault::RejectWrite);
    let err = failing
        .mcp_server(server_name)?
        .update_with(
            &McpServerInput {
                enabled: None,
                limits: None,
                target: McpTargetInput::Local {
                    command: exe_name.into(),
                    args: vec!["--b".into()],
                    cwd: None,
                    env: vec![McpKeyValue {
                        key: "TOK".into(),
                        value: Some("new-tok".into()),
                    }],
                },
            },
            &env,
        )
        .unwrap_err();
    assert_eq!(err.facts[&ErrorFact::Reason], "mcp_saved_secrets_failed");
    // Reopening with healthy backend withholds old-tok because destination changed (--a -> --b).
    let reopened = KeyStore::with_backend(backend);
    assert!(
        reopened
            .mcp_server(server_name)?
            .status_with(&env)?
            .saved_for_other_target
    );
    Ok(())
}
