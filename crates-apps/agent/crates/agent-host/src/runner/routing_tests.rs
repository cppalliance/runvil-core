//! Exercise Host routing with synthetic credentials and a private environment.

use std::process::Command;

use runvil_context::InferenceBroker as _;
use runvil_harness_journal::ForkPoint;
use tempfile::TempDir;

use super::*;

fn isolated(name: &str, vars: &[(&str, &str)]) -> bool {
    isolated_test(&format!("runner::routing_tests::{name}"), vars)
}

pub(super) fn isolated_test(name: &str, vars: &[(&str, &str)]) -> bool {
    if std::env::var("RUNVIL_TEST_ROUTING").as_deref() == Ok(name) {
        return true;
    }
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name])
        .env_clear()
        .envs(
            [
                "PATH",
                "SystemRoot",
                "TEMP",
                "TMP",
                "TMPDIR",
                "LD_LIBRARY_PATH",
                "DYLD_FALLBACK_LIBRARY_PATH",
            ]
            .into_iter()
            .filter_map(|key| std::env::var_os(key).map(|value| (key, value))),
        )
        .env("RUNVIL_TEST_ROUTING", name)
        .envs(vars.iter().copied())
        .output()
        .unwrap();
    assert!(
        child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
        "{child:?}"
    );
    false
}

#[tokio::test]
async fn startup_redaction_precedes_replay_and_is_private_to_each_job() {
    if !isolated(
        "startup_redaction_precedes_replay_and_is_private_to_each_job",
        &[],
    ) {
        return;
    }
    let dir = TempDir::new().unwrap();
    let key = "opaque-startup-value";
    runvil_host::keys::KeyStore::open_vault_only(dir.path().into())
        .set("gemini", key)
        .unwrap();
    let runtime = SharedRuntime::new()
        .with_run_credentials(false, Some(dir.path().into()))
        .start(
            PluginOptions {
                no_default: true,
                ..Default::default()
            },
            ModelOptions::default(),
            Startup::Continuation,
        )
        .await
        .unwrap();
    let mut request = RunRequest::default();
    request.model.brave_key = Some("job-only".into());
    let mut first = runtime.redactor_for(&request);
    let second = runtime.redactor();
    first.add_secret("late-value");
    let input = "opaque-startup-value job-only late-value";
    assert_eq!(first.redact_str(input), "[REDACTED] [REDACTED] [REDACTED]");
    assert_eq!(second.redact_str(input), "[REDACTED] job-only late-value");
    let help = runtime
        .render_help(&PluginOptions::default(), &[key.into()])
        .unwrap_err();
    assert_eq!(help.redactor().redact_str(key), "[REDACTED]");
    request.journal.journal = Some(dir.path().join(key));
    request.journal.replay = Some(ReplaySpec {
        parent_run_id: RunId::from_raw(1),
        fork_point: ForkPoint::PauseOrEnd,
    });
    let failure = runtime.execute(request).await.unwrap_err();
    assert!(matches!(failure.kind(), HostError::JournalNotFound(_)));
    assert_eq!(failure.redactor().redact_str(key), "[REDACTED]");
}

#[tokio::test]
async fn offline_model_options_require_offline_startup() {
    let plugins = PluginOptions {
        no_default: true,
        ..Default::default()
    };
    let options = ModelOptions {
        offline: true,
        ..Default::default()
    };
    for mode in [Startup::Live, Startup::Continuation] {
        let err = SharedRuntime::new()
            .start(plugins.clone(), options.clone(), mode)
            .await
            .unwrap_err();
        assert!(err.message.contains("offline startup"));
    }
    SharedRuntime::new()
        .start(plugins, options, Startup::Offline)
        .await
        .unwrap();
}

#[test]
fn environment_endpoint_uses_configured_key() {
    if isolated(
        "environment_endpoint_uses_configured_key",
        &[("OPENAI_BASE_URL", "https://test.invalid/v1")],
    ) {
        check_provider_key("stored-test-key");
    }
}

#[test]
fn environment_provider_key_overrides_configured_key() {
    if isolated(
        "environment_provider_key_overrides_configured_key",
        &[
            ("OPENAI_BASE_URL", "https://test.invalid/v1"),
            ("OPENAI_API_KEY", "env-test-key"),
        ],
    ) {
        check_provider_key("env-test-key");
    }
}

fn check_provider_key(expected: &str) {
    let store = runvil_host::keys::KeyStore::in_memory();
    store.set("openai", "stored-test-key").unwrap();
    for no_keyring in [false, true] {
        let mut request = RunRequest::default();
        request.resolve_credentials(&store, no_keyring).unwrap();
        // A fresh redactor only learns the key the broker actually selected.
        let mut redactor = Redactor::default();
        let result = broker::resolve_broker(
            &request.model,
            Some("openai/test"),
            None,
            &mut redactor,
            &SharedRuntime::new(),
            None,
            None,
        );
        if no_keyring && expected == "stored-test-key" {
            assert_eq!(
                result.err().unwrap().facts[&ErrorFact::Reason],
                "provider_auth"
            );
            continue;
        }
        let resolved = result.unwrap();
        assert_eq!(
            resolved.model_origin.as_deref(),
            Some("https://test.invalid")
        );
        assert_eq!(redactor.redact_str(expected), "[REDACTED]");
    }
}

#[test]
fn empty_selection_is_allowed_while_invalid_explicit_selectors_fail() {
    let mut options = ModelOptions {
        endpoints: runvil_host::keys::KeyStore::in_memory()
            .resolver()
            .environment_only()
            .with_environment(|_| None)
            .resolve()
            .unwrap()
            .endpoints,
        ..Default::default()
    };
    let resolve = |options: &ModelOptions, model| {
        broker::resolve_broker(
            options,
            model,
            None,
            &mut Redactor::default(),
            &SharedRuntime::new(),
            None,
            None,
        )
    };
    let empty = resolve(&options, None).unwrap();
    assert!(empty.broker.catalog().models().is_empty());
    assert!(empty.broker.model_selection().selected_model.is_none());
    assert!(empty.broker.model_selection().roles.is_empty());
    assert!(empty.model_origin.is_none());

    for raw in [Some("bare-model"), Some("unknown/model")] {
        let error = resolve(&options, raw).err().unwrap();
        assert_eq!(
            error.facts[&ErrorFact::Reason],
            "provider_config",
            "{error:?}"
        );
    }
    options.role_models.insert(
        "fast".into(),
        runvil_types::RoleAssignment::Scalar("unsloth/quick".into()),
    );
    let role_only = resolve(&options, None).unwrap();
    let selection = role_only.broker.model_selection();
    let fast = &selection.roles["fast"].as_scalar().unwrap().id;
    assert_eq!((fast.server(), fast.name()), ("unsloth", "quick"));
    let (roles, _) = broker::local_models(&options, None, &options.role_models).unwrap();
    assert_eq!(roles.roles, selection.roles);
    assert_eq!(roles.selected_model, selection.selected_model);

    options.offline = true;
    options.brave_key = Some("ignored-key".into());
    options.stored_brave_url = Some("invalid".into());
    let offline = resolve(&options, Some("openai/needs-a-key")).unwrap();
    assert!(offline.model_origin.is_none());
    assert!(offline.web_search.is_none());
    assert!(offline.broker.model_selection().roles.is_empty());
}

#[tokio::test]
async fn full_playback_describes_current_selections_without_opening_the_vault() {
    if !isolated(
        "full_playback_describes_current_selections_without_opening_the_vault",
        &[("RUNVIL_MODEL", "openai/from-env")],
    ) {
        return;
    }
    let dir = TempDir::new().unwrap();
    let prompt = dir.path().join("catalog.md");
    std::fs::write(
        &prompt,
        "---\nname: catalog\ndescription: Local catalog\nrunvil: 0\n---\n\n## Run\n\n```lua\nassert(#models.available() == 1)\nreturn 'ok'\n```\n",
    )
    .unwrap();
    let mut request = RunRequest::file(&prompt);
    request.plugins.no_default = true;
    request.journal.journal = Some(dir.path().join("catalog.db"));
    request.model.model = Some("unsloth/original".into());
    request
        .resolve_credentials(&runvil_host::keys::KeyStore::in_memory(), true)
        .unwrap();
    let RunOutcome::Completed {
        run_id: Some(parent_run_id),
        ..
    } = execute(request.clone()).await.unwrap()
    else {
        panic!("expected recording");
    };
    let runtime = SharedRuntime::new().with_run_credentials(false, Some(prompt));
    request.prompt = None;
    request.model.endpoints.clear();
    request.journal.replay = Some(ReplaySpec {
        parent_run_id,
        fork_point: ForkPoint::PauseOrEnd,
    });
    for model in [None, Some("google/explicit")] {
        request.model.model = model.map(str::to_owned);
        let result = runtime.execute(request.clone()).await.unwrap();
        assert!(matches!(result, RunOutcome::Completed { .. }));
    }
    assert!(runtime.default_broker.try_lock().unwrap().is_none());
}

#[tokio::test]
async fn replay_and_fresh_runs_share_workspace_and_request_precedence() {
    if !isolated(
        "replay_and_fresh_runs_share_workspace_and_request_precedence",
        &[("RUNVIL_MODEL", "unsloth/environment")],
    ) {
        return;
    }
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("main.md"), "entry").unwrap();
    std::fs::write(
        dir.path().join("runvil.toml"),
        "[models]\ndefault = 'unsloth/workspace'\nwriter = 'unsloth/workspace-writer'\njudge = 'unsloth/workspace-judge'\n",
    )
    .unwrap();
    let mut options = ModelOptions {
        stored_default_model: Some("unsloth/stored-default".into()),
        ..Default::default()
    };
    options
        .resolve_credentials(&runvil_host::keys::KeyStore::in_memory(), true)
        .unwrap();
    let runtime = SharedRuntime::new()
        .start(
            PluginOptions {
                no_default: true,
                ..Default::default()
            },
            options,
            Startup::Continuation,
        )
        .await
        .unwrap();
    let ws = runtime.open_workspace(dir.path()).await.unwrap();
    let replay = ReplaySpec {
        parent_run_id: RunId::from_raw(1),
        fork_point: ForkPoint::PauseOrEnd,
    };
    for spec in [None, Some(replay)] {
        for (model, expected) in [(None, "workspace"), (Some("unsloth/request"), "request")] {
            let mut request = ws.prompt("main.md");
            request.journal.replay.clone_from(&spec);
            request.model.model = model.map(str::to_owned);
            request.model.role_models.insert(
                "writer".into(),
                runvil_types::RoleAssignment::Scalar("unsloth/request-writer".into()),
            );
            workspace::resolve(&runtime, &mut request, &mut None)
                .await
                .unwrap();
            let raw = runtime.default_model(&request.model);
            let options = runtime
                .resolve_options(request.model, Redactor::default())
                .await
                .unwrap();
            let (roles, catalog) =
                broker::local_models(&options, raw.as_deref(), &options.role_models).unwrap();
            let broker = broker::prepare_broker(
                &options,
                raw.as_deref(),
                &mut Redactor::default(),
                &runtime,
                None,
            )
            .unwrap();
            assert_eq!(catalog, broker.catalog());
            let live = broker.model_selection();
            assert_eq!(roles.roles, live.roles);
            assert_eq!(roles.selected_model, live.selected_model);
            assert_eq!(
                roles
                    .roles
                    .get("default")
                    .and_then(|a| a.as_scalar())
                    .map(|m| &m.id)
                    .or(roles.selected_model.as_ref())
                    .unwrap()
                    .name(),
                expected
            );
            assert_eq!(
                roles.roles["writer"].as_scalar().unwrap().id.name(),
                "request-writer"
            );
            assert_eq!(
                roles.roles["judge"].as_scalar().unwrap().id.name(),
                "workspace-judge"
            );
        }
    }
}

#[test]
fn direct_search_captures_the_environment_before_stored_brave_settings() {
    let root = "https://env.invalid/private-search";
    if !isolated(
        "direct_search_captures_the_environment_before_stored_brave_settings",
        &[
            ("BRAVE_API_KEY", "env-brave-key"),
            ("BRAVE_SEARCH_BASE_URL", root),
        ],
    ) {
        return;
    }
    let store = runvil_host::keys::KeyStore::in_memory();
    store.set("brave", "saved-brave-key").unwrap();
    store
        .set_base_url("brave", Some("https://saved.invalid"))
        .unwrap();
    for (no_keyring, explicit, expected) in [
        (false, None, "env-brave-key"),
        (true, None, "env-brave-key"),
        (false, Some("explicit-brave-key"), "explicit-brave-key"),
    ] {
        let mut request = RunRequest::default();
        request.model.brave_key = explicit.map(str::to_owned);
        request.resolve_credentials(&store, no_keyring).unwrap();
        let mut redactor = Redactor::default();
        let resource = broker::direct_search(&request.model, None, &mut redactor)
            .unwrap()
            .unwrap();
        let entry = serde_json::to_value(resource).unwrap();
        assert_eq!(entry["api_key"], expected);
        assert_eq!(entry["base_url"], root);
        assert_eq!(redactor.redact_str(expected), "[REDACTED]");
    }
}

#[tokio::test]
async fn replay_validates_search_rps_without_credentials() {
    if !isolated(
        "replay_validates_search_rps_without_credentials",
        &[("RUNVIL_SEARCH_RPS", "invalid")],
    ) {
        return;
    }
    let dir = TempDir::new().unwrap();
    let prompt = dir.path().join("local.md");
    std::fs::write(
        &prompt,
        "---\nname: local\ndescription: Local\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn 'ok'\n```\n",
    )
    .unwrap();
    let path = dir.path().join("runs.db");
    let mut request = RunRequest::default();
    request.plugins.no_default = true;
    request.prompt = Some(prompt.clone());
    request.journal.journal = Some(path.clone());
    request.model.offline = true;
    request.model.search_rps = Some(2.0);
    let RunOutcome::Completed {
        run_id: Some(parent_run_id),
        ..
    } = execute(request.clone()).await.unwrap()
    else {
        panic!("expected recorded completion");
    };

    // A regular file cannot be opened as a vault directory.
    let runtime = SharedRuntime::new().with_run_credentials(false, Some(prompt));
    request.prompt = None;
    request.model.offline = false;
    request.journal.replay = Some(ReplaySpec {
        parent_run_id,
        fork_point: ForkPoint::PauseOrEnd,
    });
    for bad in [0.0, f64::NAN, 1e300] {
        request.model.search_rps = Some(bad);
        let failure = runtime.execute(request.clone()).await.unwrap_err();
        assert_eq!(
            failure.error().unwrap().facts[&ErrorFact::Reason],
            "cli_search_rps"
        );
    }
    request.model.search_rps = None;
    let failure = runtime.execute(request.clone()).await.unwrap_err();
    assert_eq!(
        failure.error().unwrap().facts[&ErrorFact::Reason],
        "env_search_rps"
    );
    request.model.search_rps = Some(0.5);
    let RunOutcome::Completed {
        run_id: Some(id), ..
    } = runtime.execute(request).await.unwrap()
    else {
        panic!("expected replay");
    };
    let journal = Journal::open_existing(&path).unwrap().unwrap();
    let manifest = journal.manifest(id).unwrap().unwrap();
    assert!(manifest["agent"].get("activation").is_none());
    assert_eq!(manifest["agent"]["plugins"]["policy"]["no_default"], true);
}

#[tokio::test]
async fn search_resource_uses_application_rate_across_jobs() {
    if !isolated(
        "search_resource_uses_application_rate_across_jobs",
        &[("RUNVIL_SEARCH_RPS", "2")],
    ) {
        return;
    }
    for (flag, expected) in [(None, 2.0), (Some(5.0), 5.0)] {
        let options = ModelOptions {
            brave_key: Some("test-search".into()),
            search_rps: flag,
            ..Default::default()
        };
        let runtime = SharedRuntime::new()
            .start(
                PluginOptions {
                    no_default: true,
                    ..Default::default()
                },
                options,
                Startup::Continuation,
            )
            .await
            .unwrap();
        let app = runtime.current_application().unwrap();
        let model = &app.model;
        let resource = broker::direct_search(model, model.search_rps, &mut Redactor::default())
            .unwrap()
            .unwrap();
        assert_eq!(serde_json::to_value(resource).unwrap()["max_rps"], expected);
        assert_eq!(runtime.search_rate(Some(8.0)).unwrap(), Some(expected));
    }
}

#[test]
fn resolve_credentials_with_preserves_brave_intent_precedence_and_single_snapshot() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingBackend {
        inner: runvil_host::keys::KeyStore,
        reads: AtomicUsize,
    }
    impl runvil_host::keys::KeyBackend for CountingBackend {
        fn get_bytes(&self, account: &str) -> Result<Option<Vec<u8>>, Error> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            let _ = (self.inner.storage_kind(), account);
            Ok(None)
        }
        fn set_bytes(&self, _account: &str, _bytes: &[u8]) -> Result<(), Error> {
            Ok(())
        }
        fn remove(&self, _account: &str) -> Result<bool, Error> {
            Ok(false)
        }
    }

    let store = runvil_host::keys::KeyStore::in_memory();
    store.set("brave", "saved-brave").unwrap();
    store
        .set_base_url("brave", Some("https://saved.invalid/res/v1"))
        .unwrap();

    // Invalid URL + saved key fails locally as brave_base_url.
    let mut saved_bad = ModelOptions::default();
    let err = saved_bad
        .resolve_credentials_with(&store, false, |name| match name {
            "BRAVE_SEARCH_BASE_URL" => Some("ftp://bad.test".into()),
            _ => None,
        })
        .unwrap_err();
    assert_eq!(err.facts[&ErrorFact::Reason], "brave_base_url");

    // Invalid URL + env key fails locally even in environment-only mode.
    let counting = Arc::new(CountingBackend {
        inner: runvil_host::keys::KeyStore::in_memory(),
        reads: AtomicUsize::new(0),
    });
    let counting_store = runvil_host::keys::KeyStore::with_backend(counting.clone());
    let mut env_bad = ModelOptions::default();
    let err = env_bad
        .resolve_credentials_with(&counting_store, true, |name| match name {
            "BRAVE_SEARCH_BASE_URL" => Some("ftp://bad.test".into()),
            "BRAVE_API_KEY" => Some("env-key".into()),
            _ => None,
        })
        .unwrap_err();
    assert_eq!(err.facts[&ErrorFact::Reason], "brave_base_url");
    assert_eq!(counting.reads.load(Ordering::Relaxed), 0);

    // Invalid URL + no key leaves unrelated model runs working.
    let mut unset_bad = ModelOptions::default();
    unset_bad
        .resolve_credentials_with(&counting_store, false, |name| match name {
            "BRAVE_SEARCH_BASE_URL" => Some("ftp://bad.test".into()),
            _ => None,
        })
        .unwrap();
    assert!(unset_bad.brave_key.is_none());
    assert!(unset_bad.stored_brave_url.is_none());

    // Explicit key beats malformed shadowed env key, and caller URL beats saved URL.
    let mut explicit = ModelOptions {
        brave_key: Some("explicit-key".into()),
        stored_brave_url: Some("https://caller.invalid/res/v1".into()),
        ..Default::default()
    };
    explicit
        .resolve_credentials_with(&store, false, |name| match name {
            "BRAVE_API_KEY" => Some("bad\nshadowed".into()),
            _ => None,
        })
        .unwrap();
    assert_eq!(explicit.brave_key.as_deref(), Some("explicit-key"));
    assert_eq!(
        explicit.stored_brave_url.as_deref(),
        Some("https://caller.invalid/res/v1")
    );

    // Env URL beats caller URL and snapshot ignores later env changes.
    let mut env_wins = ModelOptions {
        stored_brave_url: Some("https://caller.invalid/res/v1".into()),
        ..Default::default()
    };
    env_wins
        .resolve_credentials_with(&store, false, |name| match name {
            "BRAVE_SEARCH_BASE_URL" => Some("https://env.invalid/res/v1/".into()),
            _ => None,
        })
        .unwrap();
    assert_eq!(env_wins.brave_key.as_deref(), Some("saved-brave"));
    assert_eq!(
        env_wins.stored_brave_url.as_deref(),
        Some("https://env.invalid/res/v1")
    );

    // Empty explicit key fails immediately as brave_auth.
    let mut empty = ModelOptions {
        brave_key: Some(String::new()),
        ..Default::default()
    };
    let err = empty
        .resolve_credentials_with(&store, false, |_| None)
        .unwrap_err();
    assert_eq!(err.facts[&ErrorFact::Reason], "brave_auth");
}

async fn spawn_echo_model_server() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                let mut length = 0usize;
                loop {
                    line.clear();
                    if stream.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; length];
                let _ = stream.read_exact(&mut body).await;
                let parsed: serde_json::Value =
                    serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                let model = parsed["model"].as_str().unwrap_or("unknown");
                let streaming = parsed["stream"].as_bool().unwrap_or(false);
                let resp = if streaming {
                    let chunk = serde_json::json!({
                        "id": "chatcmpl-1",
                        "object": "chat.completion.chunk",
                        "model": model,
                        "choices": [{
                            "index": 0,
                            "delta": {"role": "assistant", "content": format!("reply:{model}")},
                            "finish_reason": "stop"
                        }]
                    })
                    .to_string();
                    let sse = format!("data: {chunk}\n\ndata: [DONE]\n\n");
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                        sse.len()
                    )
                } else {
                    let reply = serde_json::json!({
                        "id": "chatcmpl-1",
                        "object": "chat.completion",
                        "model": model,
                        "choices": [{
                            "index": 0,
                            "message": {"role": "assistant", "content": format!("reply:{model}")},
                            "finish_reason": "stop"
                        }]
                    })
                    .to_string();
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                        reply.len()
                    )
                };
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
    (addr, server)
}

#[tokio::test]
async fn direct_run_exposes_100_catalog_models_with_default_only_or_zero_roles() {
    let (addr, server) = spawn_echo_model_server().await;

    let resolved = runvil_host::keys::KeyStore::in_memory()
        .resolver()
        .environment_only()
        .with_environment(|key| match key {
            "UNSLOTH_BASE_URL" => Some(format!("http://{addr}/v1")),
            _ => None,
        })
        .resolve()
        .unwrap();
    let catalog_slugs: Vec<String> = (0..100).map(|i| format!("unsloth/model-{i:03}")).collect();

    for count in [0, 1, 100] {
        let mut request = RunRequest::source(
            "---\nname: panel\ndescription: Ordered choices\nrunvil: 0\nmodels:\n  clerks: {multiple: true, min: 0}\n---\n\n\
             ## Run\n\n```lua\nlocal panel = models.get_all('clerks')\n\
             for i, c in ipairs(panel) do assert(c.model_id == string.format('model-%03d', 100-i)) end\n\
             if #panel == 0 then return 'empty' end\nreturn #panel .. ':' .. models.infer(panel[#panel], 'ping')\n```\n",
        );
        request.plugins.no_default = true;
        request.model.endpoints = resolved.endpoints.clone();
        let members = catalog_slugs
            .iter()
            .rev()
            .take(count)
            .cloned()
            .map(Into::into)
            .collect();
        request
            .model
            .role_models
            .insert("clerks".into(), RoleAssignment::List(members));
        let RunOutcome::Completed { output, .. } = execute(request).await.unwrap() else {
            panic!("expected direct panel completion");
        };
        let expected = if count == 0 {
            "empty".to_owned()
        } else {
            format!("{count}:reply:model-{:03}", 100 - count)
        };
        assert_eq!(output, Some(expected));
    }

    let dir = TempDir::new().unwrap();
    let explicit_prompt = dir.path().join("explicit.md");
    std::fs::write(
        &explicit_prompt,
        "---\nname: explicit\ndescription: Pick from 100\nrunvil: 0\n---\n\n## Run\n\n```lua\nlocal all = models.available()\nassert(#all == 100, 'expected 100, got ' .. #all)\nreturn models.infer(all[100], 'ping')\n```\n",
    )
    .unwrap();
    let implicit_prompt = dir.path().join("implicit.md");
    std::fs::write(
        &implicit_prompt,
        "---\nname: implicit\ndescription: Implicit default\nrunvil: 0\n---\n\n## Run\n\n```lua\nlocal all = models.available()\nassert(#all == 100)\nreturn models.infer('ping')\n```\n",
    )
    .unwrap();

    // 1. 100 catalog models with only `default` bound.
    let mut default_req = RunRequest::file(&implicit_prompt);
    default_req.plugins.no_default = true;
    default_req.model.endpoints = resolved.endpoints.clone();
    default_req.model.model = Some("unsloth/model-000".into());
    default_req.model.catalog_models = catalog_slugs.clone();
    let RunOutcome::Completed { output, .. } = execute(default_req).await.unwrap() else {
        panic!("expected completion with default + 100 catalog models");
    };
    assert_eq!(output.as_deref(), Some("reply:model-000"));

    // 2. 100 catalog models with ZERO roles bound: explicit handle works.
    let mut zero_explicit = RunRequest::file(&explicit_prompt);
    zero_explicit.plugins.no_default = true;
    zero_explicit.model.endpoints = resolved.endpoints.clone();
    zero_explicit.model.catalog_models = catalog_slugs.clone();
    let RunOutcome::Completed { output, .. } = execute(zero_explicit).await.unwrap() else {
        panic!("expected completion with zero roles and explicit catalog handle");
    };
    assert_eq!(output.as_deref(), Some("reply:model-099"));

    // 3. 100 catalog models with ZERO roles bound: implicit `models.infer` fails cleanly at call site.
    let mut zero_implicit = RunRequest::file(&implicit_prompt);
    zero_implicit.plugins.no_default = true;
    zero_implicit.model.endpoints = resolved.endpoints;
    zero_implicit.model.catalog_models = catalog_slugs;
    let err = execute(zero_implicit).await.unwrap_err();
    assert!(
        matches!(err.kind(), HostError::Runtime { error, .. } if error.code == ErrorCode::ModelRequired),
        "{err:?}"
    );

    server.abort();
}
