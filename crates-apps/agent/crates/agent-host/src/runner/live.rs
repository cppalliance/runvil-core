//! Per-run live services. Only the Driver decides if a request is live.

use std::path::PathBuf;
use std::sync::Arc;

use runvil_context::InferenceBroker;
use runvil_harness::RunSetup;
use runvil_harness::harness::{DiscardRecorder, HostResources};
use runvil_harness::vfs::{AcquireContext, ExecId, RealBackend, Vfs, VfsAccess, VfsError, VfsRef};
use runvil_harness_journal::Session;
use runvil_host::client::WebSearchResource;
use runvil_types::{Error, ErrorCode, ErrorFact, ModelSelection, with_fact};

use super::broker::{self, BrokerResolution};
use super::metadata::conflict;
use super::{ExecEnv, GatewayConnector, ModelOptions, Redactor, RunCancel, SharedRuntime};

impl SharedRuntime {
    async fn fresh(
        &self,
        options: &mut ModelOptions,
        raw_model: Option<&str>,
        search_rps: Option<f64>,
        redactor: &mut Redactor,
        cancel: Option<&RunCancel>,
        read: impl AsyncFnOnce(ModelOptions, Redactor) -> Result<ModelOptions, Error>,
    ) -> Result<BrokerResolution, Error> {
        // The read belongs inside the publication gate. Otherwise a slow
        // read can overwrite a newer key even if the swap itself is atomic.
        let shared = !options.offline
            && options.model.is_none()
            && options.role_models.is_empty()
            && options.workspace_roles.is_empty()
            && options.catalog_models.is_empty()
            && !self
                .credentials
                .as_ref()
                .is_some_and(|policy| policy.no_keyring);
        let resolve = async {
            let default = if shared {
                Some(self.default_broker.lock().await)
            } else {
                None
            };
            *options = read(options.clone(), redactor.clone()).await?;
            broker::resolve_broker(
                options, raw_model, search_rps, redactor, &self.pool, default, cancel,
            )
        };
        let Some(cancel) = cancel else {
            return resolve.await;
        };
        // Stop waiting for the gate or the store. A blocking lookup may
        // finish on its worker, but only this future can publish the result.
        tokio::select! {
            biased;
            () = cancel.canceled() => Err(Error::canceled()),
            result = resolve => result,
        }
    }
}

async fn fresh_gateway(
    runtime: &SharedRuntime,
    connector: GatewayConnector,
    options: &mut ModelOptions,
    raw_model: Option<&str>,
    search_rps: Option<f64>,
    redactor: &mut Redactor,
    cancel: Option<&RunCancel>,
) -> Result<BrokerResolution, Error> {
    let resolve = async {
        let gateway_config = (connector.connect)().await?;
        let probe = runtime
            .pool
            .gateway(gateway_config.clone().with_request_limits(
                broker::MODEL_RECEIVE_TIMEOUT,
                broker::MODEL_MAX_RESPONSE_BYTES,
            ))?;
        *options = runtime
            .resolve_options(options.clone(), redactor.clone())
            .await?;
        let mut bindings =
            broker::gateway_bindings(options, raw_model, &ModelSelection::default())?;
        let (mut daemon_catalog, daemon_selection) = probe
            .fetch_models_for_roles(None, Some(false), |role| bindings.inherits(role))
            .await?
            .into_parts()?;
        bindings.inherit_daemon(&daemon_selection)?;
        let first = broker::resolve_gateway_broker(
            options,
            &bindings,
            search_rps,
            redactor,
            &runtime.pool,
            gateway_config.clone(),
            &daemon_catalog,
        );
        match first {
            Ok(resolved) => Ok(resolved),
            Err(err)
                if matches!(
                    err.facts
                        .get(&runvil_types::ErrorFact::Reason)
                        .and_then(serde_json::Value::as_str),
                    Some("provider_auth" | "provider_config")
                ) =>
            {
                let missing = broker::missing_gateway_servers(options, &bindings, &daemon_catalog);
                let mut discovered_any = false;
                for server in missing {
                    if let Ok(list) = probe
                        .fetch_models_for_roles(Some(&server), Some(true), |_| false)
                        .await
                        && let Ok(extra) = list.into_catalog()
                        && !extra.models().is_empty()
                    {
                        daemon_catalog = broker::merge_catalogs(&daemon_catalog, &extra)?;
                        discovered_any = true;
                    }
                }
                if !discovered_any {
                    return Err(err);
                }
                broker::resolve_gateway_broker(
                    options,
                    &bindings,
                    search_rps,
                    redactor,
                    &runtime.pool,
                    gateway_config,
                    &daemon_catalog,
                )
            }
            Err(err) => Err(err),
        }
    };
    let Some(cancel) = cancel else {
        return resolve.await;
    };
    tokio::select! {
        biased;
        () = cancel.canceled() => Err(Error::canceled()),
        result = resolve => result,
    }
}

pub(super) struct Routing {
    broker: Result<Arc<dyn InferenceBroker>, Error>,
    model_origin: Option<String>,
    web_search: Option<WebSearchResource>,
}

impl Routing {
    pub(super) async fn new(env: &mut ExecEnv) -> Result<Self, Error> {
        let runtime = &env.hooks.runtime;
        let options = &mut env.request.model;
        let search_rps = runtime.search_rate(options.search_rps)?;
        if options.offline || env.jstate.playback {
            return Ok(Self {
                broker: Err(Error::unavailable()),
                model_origin: None,
                web_search: None,
            });
        }
        let result = if let Some(connector) = runtime.gateway.clone() {
            fresh_gateway(
                runtime,
                connector,
                options,
                env.assets.raw_model.as_deref(),
                search_rps,
                &mut env.redactor,
                env.hooks.cancel.as_ref(),
            )
            .await
        } else {
            runtime
                .fresh(
                    options,
                    env.assets.raw_model.as_deref(),
                    search_rps,
                    &mut env.redactor,
                    env.hooks.cancel.as_ref(),
                    async |options, redactor| runtime.resolve_options(options, redactor).await,
                )
                .await
        };
        Self::resolved(
            result,
            env.request.journal.replay.is_some(),
            options,
            search_rps,
            &mut env.redactor,
        )
    }

    fn resolved(
        result: Result<BrokerResolution, Error>,
        continuation: bool,
        options: &ModelOptions,
        search_rps: Option<f64>,
        redactor: &mut Redactor,
    ) -> Result<Self, Error> {
        match result {
            Ok(resolved) => Ok(Self {
                broker: Ok(resolved.broker),
                model_origin: resolved.model_origin,
                web_search: resolved.web_search,
            }),
            Err(error) if continuation && error.code != ErrorCode::Canceled => {
                // Search can still run with its own credentials after a model failure.
                let web_search = broker::direct_search(options, search_rps, redactor)
                    .ok()
                    .flatten();
                Ok(Self {
                    broker: Err(error),
                    model_origin: None,
                    web_search,
                })
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn trace_origin(&self) -> Option<String> {
        self.model_origin.clone()
    }

    pub(super) fn resources(&self, offline: bool) -> Result<HostResources, Error> {
        let mut resources = HostResources::new();
        super::rag::Settings::for_process(!offline).provide(
            &mut resources,
            offline,
            None,
            false,
        )?;
        let current = self.web_search.clone();
        runvil_host::provide_web_search(&mut resources, move || current.clone())
            .map_err(|err| with_fact(err, ErrorFact::Reason, "plugin_resources"))?;
        Ok(resources)
    }

    pub(super) fn setup(self, session: Option<&Session>, args_json: String) -> RunSetup {
        let timer = Arc::new(tokio::time::sleep);
        match (session, self.broker) {
            (Some(session), Ok(broker)) => session.setup(broker, timer),
            (Some(session), Err(reason)) => session.setup_offline(reason, timer),
            (None, Ok(broker)) => {
                RunSetup::new(Arc::new(DiscardRecorder::default()), broker, timer).args(args_json)
            }
            (None, Err(reason)) => {
                RunSetup::offline(Arc::new(DiscardRecorder::default()), reason, timer)
                    .args(args_json)
            }
        }
    }
}

/// Router acquires the mount only for a real operation, not when creating
/// the Engine's access handle or replaying a recorded file receipt.
struct Workdir {
    path: Option<PathBuf>,
    backend: Option<RealBackend>,
}

impl Vfs for Workdir {
    fn acquire(&mut self, cx: &AcquireContext) -> Result<Box<dyn VfsAccess>, VfsError> {
        if let Some(backend) = &mut self.backend {
            return backend.acquire(cx);
        }
        let path = self.path.as_ref().ok_or_else(|| VfsError::Backend {
            message: "supply a workdir to continue live file operations".into(),
        })?;
        self.backend.insert(RealBackend::rooted(path)?).acquire(cx)
    }

    fn release(&mut self, id: ExecId) -> Result<(), VfsError> {
        self.backend
            .as_mut()
            .map_or(Ok(()), |backend| backend.release(id))
    }
}

pub(super) fn vfs(env: &ExecEnv) -> Result<Option<VfsRef>, Error> {
    let path = &env.request.workdir;
    if let Some(parent) = &env.jstate.pinned {
        if parent.agent["version"] != 1 {
            return Err(conflict("missing or unsupported Agent metadata"));
        }
        if parent.agent["policy"]["workspace"] != super::workspace::grants(&env.request.origin) {
            return Err(conflict("workspace permissions changed"));
        }
    }
    if let super::Origin::Workspace(ws) = &env.request.origin
        && let Some(vfs) = ws.vfs(path.as_deref())?
    {
        if path.is_none()
            && env
                .jstate
                .pinned
                .as_ref()
                .is_some_and(|parent| parent.agent["policy"]["vfs"] == "workdir")
        {
            return Err(conflict("workspace replay requires the recorded workdir"));
        }
        return Ok(Some(vfs));
    }
    if let Some(parent) = &env.jstate.pinned
        && (path.is_some() || parent.agent["policy"]["vfs"] == "workdir")
    {
        return Ok(Some(
            VfsRef::builder()
                .mount(
                    "/",
                    Workdir {
                        path: path.clone(),
                        backend: None,
                    },
                )
                .build(),
        ));
    }
    path.as_deref().map(super::build_vfs).transpose()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use runvil_host::keys::KeyStore;
    use runvil_types::{ErrorCode, ModelId};

    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn unconfirmed_daemon_default_only_blocks_runs_that_inherit_it() {
        use runvil_host::client::{GatewayConfig, ModelsListResponse};
        use runvil_types::{ModelCatalog, ModelDescriptor};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let good = ModelId::new("other", "good").unwrap();
        let short = ModelId::new("runpod", "team/m").unwrap();
        let catalog = ModelCatalog::new(
            [good.clone(), short.clone()].map(|id| ModelDescriptor::new(id, "", None, None)),
        )
        .unwrap();
        let listing = ModelsListResponse::from_catalog(&catalog).with_selection(ModelSelection {
            selected_model: Some(short),
            ..Default::default()
        });
        let body = serde_json::to_string(&listing).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config =
            GatewayConfig::from_url(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                assert!(line.starts_with("GET /v1/models?discover=false "));
                loop {
                    line.clear();
                    assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let runtime = SharedRuntime::new()
            .with_gateway_connector(move || Box::pin(std::future::ready(Ok(config.clone()))));
        let resolve = async |model| {
            fresh_gateway(
                &runtime,
                runtime.gateway.clone().unwrap(),
                &mut ModelOptions {
                    model,
                    ..Default::default()
                },
                None,
                None,
                &mut Redactor::default(),
                None,
            )
            .await
        };
        let broker = resolve(Some("other/good".into())).await.unwrap().broker;
        assert_eq!(broker.model_selection().selected_model, Some(good));
        assert_eq!(broker.catalog().models().len(), 1);
        let error = resolve(None).await.err().unwrap();
        assert_eq!(error.code, ErrorCode::MalformedResponse);
        assert!(error.message.contains("RunPod"));
        server.await.unwrap();
    }

    fn defaults(key: Option<&str>) -> ModelOptions {
        let resolved = KeyStore::in_memory()
            .resolver()
            .environment_only()
            .with_environment(|name| {
                (name == "GEMINI_API_KEY")
                    .then_some(key)
                    .flatten()
                    .map(str::to_owned)
            })
            .resolve()
            .unwrap();
        ModelOptions {
            endpoints: resolved.endpoints,
            stored_default_model: Some("gemini/pro".into()),
            ..Default::default()
        }
    }

    async fn refresh(
        runtime: &SharedRuntime,
        options: ModelOptions,
        read: impl Future<Output = Result<ModelOptions, Error>>,
    ) -> Result<Arc<dyn InferenceBroker>, Error> {
        let mut request = options;
        let raw = request.model.clone();
        Ok(runtime
            .fresh(
                &mut request,
                raw.as_deref(),
                None,
                &mut Redactor::default(),
                None,
                async |_, _| read.await,
            )
            .await?
            .broker)
    }

    #[tokio::test]
    async fn run_cancel_releases_a_blocked_read_and_prevents_a_late_swap() {
        let runtime = SharedRuntime::new();
        let initial = refresh(&runtime, ModelOptions::default(), async {
            Ok(defaults(Some("initial")))
        })
        .await
        .unwrap();
        let cancel = RunCancel::new();
        let mut options = ModelOptions::default();
        let mut redactor = Redactor::default();
        let (started, waiting) = tokio::sync::oneshot::channel();
        let pending = runtime.fresh(
            &mut options,
            None,
            None,
            &mut redactor,
            Some(&cancel),
            async |_, _| {
                started.send(()).unwrap();
                std::future::pending().await
            },
        );
        tokio::pin!(pending);
        tokio::select! {
            result = &mut pending => panic!("read returned early: {:?}", result.err()),
            result = waiting => result.unwrap(),
        }
        assert!(runtime.default_broker.try_lock().is_err());
        cancel.cancel();
        let error = tokio::time::timeout(std::time::Duration::from_secs(2), pending)
            .await
            .expect("cancel interrupts the store wait")
            .err()
            .unwrap();
        assert_eq!(error.code, ErrorCode::Canceled);
        assert!(runtime.default_broker.try_lock().is_ok());

        // Cancellation in the same poll as a successful read cannot rely on
        // the select loop getting another chance to observe the token.
        let late = RunCancel::new();
        let error = runtime
            .fresh(
                &mut ModelOptions::default(),
                None,
                None,
                &mut Redactor::default(),
                Some(&late),
                async |_, _| {
                    late.cancel();
                    Ok(defaults(Some("discarded")))
                },
            )
            .await
            .err()
            .unwrap();
        assert_eq!(error.code, ErrorCode::Canceled);
        let unchanged = refresh(&runtime, ModelOptions::default(), async {
            Ok(defaults(Some("initial")))
        })
        .await
        .unwrap();
        assert!(Arc::ptr_eq(&initial, &unchanged));
    }

    #[tokio::test]
    async fn default_gate_covers_the_read_and_reuses_only_the_current_snapshot() {
        let runtime = SharedRuntime::new();
        let (release, wait) = tokio::sync::oneshot::channel();
        let old = refresh(&runtime, ModelOptions::default(), async {
            let old = defaults(Some("old"));
            wait.await.unwrap();
            Ok(old)
        });
        tokio::pin!(old);
        tokio::select! {
            biased;
            _ = &mut old => panic!("read must still be waiting"),
            () = std::future::ready(()) => {}
        }
        let started = std::sync::atomic::AtomicBool::new(false);
        let newer = refresh(&runtime, ModelOptions::default(), async {
            started.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(defaults(Some("new")))
        });
        tokio::pin!(newer);
        tokio::select! {
            biased;
            _ = &mut newer => panic!("a second read overtook the first"),
            () = std::future::ready(()) => {}
        }
        assert!(!started.load(std::sync::atomic::Ordering::SeqCst));
        release.send(()).unwrap();
        let first = old.await.unwrap();
        let second = newer.await.unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        let again = refresh(&runtime, ModelOptions::default(), async {
            Ok(defaults(Some("new")))
        })
        .await
        .unwrap();
        assert!(Arc::ptr_eq(&second, &again));
        let current = runtime.default_broker.try_lock().unwrap();
        let endpoint = current.as_ref().unwrap().routes().next().unwrap().2;
        assert_eq!(endpoint.key().unwrap().expose_secret(), "new");
    }

    #[tokio::test]
    async fn failed_removed_and_cancelled_reads_never_serve_a_stale_default() {
        let runtime = SharedRuntime::new();
        let initial = refresh(&runtime, ModelOptions::default(), async {
            Ok(defaults(Some("initial")))
        })
        .await
        .unwrap();
        {
            let pending = refresh(&runtime, ModelOptions::default(), std::future::pending());
            tokio::pin!(pending);
            tokio::select! {
                biased;
                _ = &mut pending => panic!("read must still be waiting"),
                () = std::future::ready(()) => {}
            }
            assert!(runtime.default_broker.try_lock().is_err());
        }
        assert!(runtime.default_broker.try_lock().is_ok());
        assert!(
            refresh(&runtime, ModelOptions::default(), async {
                Err(Error::unavailable())
            })
            .await
            .is_err()
        );
        for _ in 0..2 {
            let error = refresh(&runtime, ModelOptions::default(), async {
                Ok(defaults(None))
            })
            .await
            .err()
            .unwrap();
            assert_eq!(error.facts[&ErrorFact::Reason], "provider_auth");
        }
        let next = refresh(&runtime, ModelOptions::default(), async {
            Ok(defaults(Some("replacement")))
        })
        .await
        .unwrap();
        assert!(!Arc::ptr_eq(&initial, &next));
    }

    #[tokio::test]
    async fn overrides_and_environment_only_jobs_leave_the_default_slot_alone() {
        let runtime = SharedRuntime::new();
        let model = ModelOptions {
            model: Some("gemini/flash".into()),
            ..Default::default()
        };
        let roles = ModelOptions {
            role_models: BTreeMap::from([(
                "fast".into(),
                runvil_types::RoleAssignment::Scalar("gemini/flash".into()),
            )]),
            ..Default::default()
        };
        let env = runtime.clone().with_run_credentials(true, None);
        for (source, options) in [
            (&runtime, model),
            (&runtime, roles),
            (&env, ModelOptions::default()),
        ] {
            let mut resolved = defaults(Some("local"));
            resolved.role_models.clone_from(&options.role_models);
            refresh(source, options, async { Ok(resolved) })
                .await
                .unwrap();
            assert!(runtime.default_broker.try_lock().unwrap().is_none());
        }
        let initial = refresh(&runtime, ModelOptions::default(), async {
            Ok(defaults(Some("saved")))
        })
        .await
        .unwrap();
        assert!(
            refresh(&env, ModelOptions::default(), async { Ok(defaults(None)) })
                .await
                .is_err()
        );
        let again = refresh(&runtime, ModelOptions::default(), async {
            Ok(defaults(Some("saved")))
        })
        .await
        .unwrap();
        assert!(Arc::ptr_eq(&initial, &again));
    }

    #[tokio::test]
    async fn first_live_model_freezes_credentials_across_a_later_default_change() {
        if !super::super::routing_tests::isolated_test(
            "runner::live::tests::first_live_model_freezes_credentials_across_a_later_default_change",
            &[],
        ) {
            return;
        }
        let dir = TempDir::new().unwrap();
        let store = KeyStore::open_vault_only(dir.path().into());
        let save = |key| {
            store
                .upsert_custom_endpoint(
                    "local-test",
                    "Test",
                    "http://localhost:9988/v1",
                    runvil_host::client::Dialect::OpenAi,
                    Some(key),
                )
                .unwrap();
        };
        save("first-test-key");
        store.set_default_model(Some("local-test/two")).unwrap();
        let runtime = SharedRuntime::new().with_run_credentials(false, Some(dir.path().into()));
        let mut options = ModelOptions {
            role_models: BTreeMap::from([(
                "writer".into(),
                runvil_types::RoleAssignment::Scalar("local-test/one".into()),
            )]),
            ..Default::default()
        };
        let raw = runtime.default_model(&options);
        let resolved = runtime
            .fresh(
                &mut options,
                raw.as_deref(),
                None,
                &mut Redactor::default(),
                None,
                async |opts, redactor| runtime.resolve_options(opts, redactor).await,
            )
            .await
            .unwrap()
            .broker;
        let first = ModelId::new("local-test", "one").unwrap();
        let second = ModelId::new("local-test", "two").unwrap();
        assert_eq!(
            resolved.model_selection().roles["writer"]
                .as_scalar()
                .unwrap()
                .id,
            first
        );
        assert_eq!(
            resolved.model_selection().roles["default"]
                .as_scalar()
                .unwrap()
                .id,
            second
        );
        save("second-test-key");
        store.set_default_model(Some("local-test/three")).unwrap();
        assert_eq!(
            resolved.model_selection().roles["default"]
                .as_scalar()
                .unwrap()
                .id,
            second
        );
        assert_eq!(resolved.catalog().models().len(), 2);
        let snapshot = &options;
        let key = |options: &ModelOptions| {
            options
                .endpoints
                .iter()
                .find(|ep| ep.id() == "local-test")
                .unwrap()
                .key()
                .unwrap()
                .expose_secret()
                .to_owned()
        };
        assert_eq!(key(snapshot), "first-test-key");
        let next = runtime
            .resolve_options(ModelOptions::default(), Redactor::default())
            .await
            .unwrap();
        assert_eq!(key(&next), "second-test-key");
        assert_eq!(
            next.stored_default_model.as_deref(),
            Some("local-test/three")
        );
        assert!(runtime.default_broker.try_lock().unwrap().is_none());
    }

    #[test]
    fn continuation_preserves_model_error_and_independent_search() {
        let options = ModelOptions {
            brave_key: Some("search-canary".into()),
            ..Default::default()
        };
        let mut redactor = Redactor::default();
        let error = Error::setup("provider_auth", "missing model key");
        assert!(
            Routing::resolved(Err(error.clone()), false, &options, None, &mut redactor).is_err()
        );
        let routing =
            Routing::resolved(Err(error.clone()), true, &options, Some(3.0), &mut redactor)
                .unwrap();
        assert_eq!(routing.broker.err().unwrap().message, error.message);
        assert!(routing.web_search.is_some());
        assert_eq!(redactor.redact_str("search-canary"), "[REDACTED]");
    }

    #[tokio::test]
    async fn offline_startup_uses_run_credentials_for_live_replay() {
        if !super::super::routing_tests::isolated_test(
            "runner::live::tests::offline_startup_uses_run_credentials_for_live_replay",
            &[],
        ) {
            return;
        }
        let dir = TempDir::new().unwrap();
        let store = KeyStore::open_vault_only(dir.path().into());
        let model_key = "offline-replay-model-canary";
        let search_key = "offline-replay-brave-canary";
        let search_root = "http://localhost:9986/private-search";
        store.set("brave", search_key).unwrap();
        store.set_base_url("brave", Some(search_root)).unwrap();
        store
            .upsert_custom_endpoint(
                "local-test",
                "Test",
                "http://localhost:9988/v1",
                runvil_host::client::Dialect::OpenAi,
                Some(model_key),
            )
            .unwrap();
        store.set_default_model(Some("local-test/default")).unwrap();
        let runtime = SharedRuntime::new()
            .with_run_credentials(false, Some(dir.path().into()))
            .start(
                crate::PluginOptions {
                    no_default: true,
                    ..Default::default()
                },
                ModelOptions::default(),
                super::super::Startup::Offline,
            )
            .await
            .unwrap();
        assert!(
            runtime
                .application
                .as_ref()
                .unwrap()
                .model
                .endpoints
                .is_empty()
        );
        let redactor = Redactor::default();
        let mut options = ModelOptions::default();
        let mut redactor = redactor;
        let result = runtime
            .fresh(
                &mut options,
                None,
                Some(2.0),
                &mut redactor,
                None,
                async |opts, redactor| runtime.resolve_options(opts, redactor).await,
            )
            .await;
        let routing = Routing::resolved(result, true, &options, Some(2.0), &mut redactor).unwrap();
        let resolved = routing.broker.unwrap();
        assert_eq!(
            resolved.model_selection().roles["default"]
                .as_scalar()
                .unwrap()
                .id,
            ModelId::new("local-test", "default").unwrap()
        );
        let search = serde_json::to_value(routing.web_search.unwrap()).unwrap();
        assert_eq!(search["api_key"], search_key);
        assert_eq!(search["base_url"], search_root);
        assert_eq!(search["max_rps"], 2.0);
        assert_eq!(redactor.redact_str(model_key), "[REDACTED]");
        assert_eq!(redactor.redact_str(search_key), "[REDACTED]");
    }
}
