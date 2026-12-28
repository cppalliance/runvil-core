//! Standalone Host consumer tests for `host-plugins`: exercises linked
//! C ABI Plugins (`runvil-plugin-sdk`) with zero Engine or Harness crates.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use host_plugins::{HostResources, PluginSet};
use runvil_plugin::Pack;
use runvil_plugin::testing::TestCall;
use runvil_plugin_sdk as sdk;
use runvil_types::{Error, ErrorCode, ErrorFact, ToolId, ToolOutput};
use serde_json::{Value, json};

#[derive(Default)]
struct Trace {
    events: Mutex<Vec<String>>,
    loads: AtomicUsize,
    attaches: AtomicUsize,
    detaches: AtomicUsize,
    run_begins: AtomicUsize,
    run_ends: AtomicUsize,
    pack_deletes: AtomicUsize,
    call_drops: AtomicUsize,
}

impl Trace {
    fn push(&self, event: impl Into<String>) {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(event.into());
    }

    fn take_events(&self) -> Vec<String> {
        std::mem::take(
            &mut *self
                .events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

// Each test observes the same linked entry's global lifecycle counters.
static TRACE_OWNER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static SIBLING_TRACE: std::sync::LazyLock<Trace> = std::sync::LazyLock::new(Trace::default);
static UNUSED_RUNS: AtomicUsize = AtomicUsize::new(0);

struct SiblingPlugin {
    cred_tag: String,
}

impl Drop for SiblingPlugin {
    fn drop(&mut self) {
        SIBLING_TRACE.push("plugin_unload");
    }
}

struct SiblingHost {
    cred_tag: String,
    host_tag: String,
    run_seq: AtomicUsize,
}

impl Drop for SiblingHost {
    fn drop(&mut self) {
        SIBLING_TRACE.detaches.fetch_add(1, Ordering::SeqCst);
        SIBLING_TRACE.push(format!("host_detach:{}", self.host_tag));
    }
}

struct SiblingRun {
    cred_tag: String,
    host_tag: String,
    run_no: usize,
    calls: AtomicUsize,
}

impl Drop for SiblingRun {
    fn drop(&mut self) {
        SIBLING_TRACE.run_ends.fetch_add(1, Ordering::SeqCst);
        SIBLING_TRACE.push(format!("run_end:{}:{}", self.host_tag, self.run_no));
    }
}

struct SiblingPack {
    pack_fqn: String,
    run: Arc<SiblingRun>,
}

impl Drop for SiblingPack {
    fn drop(&mut self) {
        SIBLING_TRACE.pack_deletes.fetch_add(1, Ordering::SeqCst);
        SIBLING_TRACE.push(format!("pack_delete:{}", self.pack_fqn));
    }
}

impl sdk::Plugin for SiblingPlugin {
    const NAME: &'static str = "siblings";
    const VERSION: &'static str = "1.0.0";
    const PACKS: &'static [sdk::PackInfo] = &[
        sdk::PackInfo::new("acme/alpha")
            .description("First sibling Pack")
            .help("# Alpha Pack\n"),
        sdk::PackInfo::new("acme/beta").description("Second sibling Pack"),
    ];

    fn load(resources: &str) -> Result<Self, sdk::Refusal> {
        SIBLING_TRACE.loads.fetch_add(1, Ordering::SeqCst);
        let parsed: Value = serde_json::from_str(resources)
            .map_err(|_| sdk::Refusal::new("malformed resources"))?;
        let cred_tag = parsed
            .get("acme/tok")
            .and_then(Value::as_str)
            .unwrap_or("anon")
            .to_owned();
        SIBLING_TRACE.push(format!("plugin_load:{cred_tag}"));
        Ok(Self { cred_tag })
    }

    fn attach_host(
        &self,
        resources: &str,
    ) -> Result<Option<Box<dyn sdk::PluginHost>>, sdk::Refusal> {
        let parsed: Value =
            serde_json::from_str(resources).map_err(|_| sdk::Refusal::new("bad resources"))?;
        if parsed.get("acme/refuse").and_then(Value::as_bool) == Some(true) {
            return Err(sdk::Refusal::new("siblings refused attachment"));
        }
        let host_tag = parsed
            .get("acme/workspace")
            .and_then(Value::as_str)
            .unwrap_or("default")
            .to_owned();
        SIBLING_TRACE.attaches.fetch_add(1, Ordering::SeqCst);
        SIBLING_TRACE.push(format!("host_attach:{host_tag}"));
        Ok(Some(Box::new(SiblingHost {
            cred_tag: self.cred_tag.clone(),
            host_tag,
            run_seq: AtomicUsize::new(0),
        })))
    }

    fn tools(&self, pack: &str) -> Vec<sdk::ToolInfo> {
        let tool_name = if pack == "acme/alpha" { "ping" } else { "pong" };
        vec![sdk::ToolInfo::new(
            tool_name,
            "Echoes lifecycle facts.",
            json!({"type": "object", "properties": {}}),
        )]
    }

    fn tool_help(&self, pack: &str, tool: &str) -> &str {
        if pack == "acme/alpha" && tool == "ping" {
            "# Ping notes"
        } else {
            ""
        }
    }
}

impl sdk::PluginHost for SiblingHost {
    fn begin_run(&self, _resources: &str) -> Result<Box<dyn sdk::PluginRun>, sdk::Refusal> {
        let run_no = self.run_seq.fetch_add(1, Ordering::SeqCst) + 1;
        SIBLING_TRACE.run_begins.fetch_add(1, Ordering::SeqCst);
        SIBLING_TRACE.push(format!("run_begin:{}:{run_no}", self.host_tag));
        Ok(Box::new(SiblingRunHolder(Arc::new(SiblingRun {
            cred_tag: self.cred_tag.clone(),
            host_tag: self.host_tag.clone(),
            run_no,
            calls: AtomicUsize::new(0),
        }))))
    }
}

struct SiblingRunHolder(Arc<SiblingRun>);

impl sdk::PluginRun for SiblingRunHolder {
    fn new_pack(&self, pack: &str, _resources: &str) -> Result<Box<dyn sdk::Pack>, sdk::Refusal> {
        SIBLING_TRACE.push(format!("pack_new:{pack}:{}", self.0.run_no));
        Ok(Box::new(SiblingPack {
            pack_fqn: pack.to_owned(),
            run: Arc::clone(&self.0),
        }))
    }
}

struct ParkDropGuard;
impl Drop for ParkDropGuard {
    fn drop(&mut self) {
        SIBLING_TRACE.call_drops.fetch_add(1, Ordering::SeqCst);
    }
}

impl sdk::Pack for SiblingPack {
    fn tools(&self) -> Vec<sdk::ToolInfo> {
        let name = if self.pack_fqn == "acme/alpha" {
            "ping"
        } else {
            "pong"
        };
        vec![
            sdk::ToolInfo::new(
                name,
                "Echoes lifecycle facts.",
                json!({"type": "object", "properties": {}}),
            ),
            sdk::ToolInfo::new(
                "park",
                "Parks forever until canceled.",
                json!({"type": "object", "properties": {}}),
            ),
        ]
    }

    fn call<'a>(
        &'a self,
        call: sdk::ToolCall<'a>,
    ) -> sdk::BoxFuture<'a, Result<sdk::ToolOutput, sdk::ToolError>> {
        if call.tool() == "park" {
            return Box::pin(async move {
                let _guard = ParkDropGuard;
                std::future::pending::<Result<sdk::ToolOutput, sdk::ToolError>>().await
            });
        }
        let n = self.run.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let resources: Value = serde_json::from_str(call.resources()).unwrap_or_else(|_| json!({}));
        let res_tag = resources
            .get("acme/res")
            .and_then(Value::as_str)
            .unwrap_or("none")
            .to_owned();
        let reply = format!(
            "cred={} host={} run={} call={n} res={res_tag}",
            self.run.cred_tag, self.run.host_tag, self.run.run_no
        );
        Box::pin(async move { Ok(sdk::ToolOutput::trusted(reply)) })
    }
}

struct UnusedPlugin;

struct UnusedHost;

impl sdk::Plugin for UnusedPlugin {
    const NAME: &'static str = "unused";
    const VERSION: &'static str = "1.0.0";
    const PACKS: &'static [sdk::PackInfo] = &[sdk::PackInfo::new("other/unused")];

    fn load(_resources: &str) -> Result<Self, sdk::Refusal> {
        Ok(UnusedPlugin)
    }

    fn attach_host(
        &self,
        resources: &str,
    ) -> Result<Option<Box<dyn sdk::PluginHost>>, sdk::Refusal> {
        let parsed: Value =
            serde_json::from_str(resources).map_err(|_| sdk::Refusal::new("bad resources"))?;
        if parsed.get("acme/fail").and_then(Value::as_bool) == Some(true) {
            return Err(sdk::Refusal::new("unused refused selected attach"));
        }
        Ok(Some(Box::new(UnusedHost)))
    }
}

impl sdk::PluginHost for UnusedHost {
    fn begin_run(&self, _resources: &str) -> Result<Box<dyn sdk::PluginRun>, sdk::Refusal> {
        UNUSED_RUNS.fetch_add(1, Ordering::SeqCst);
        Err(sdk::Refusal::new("unused should never start a run"))
    }
}

struct RefusingAttachPlugin;

impl sdk::Plugin for RefusingAttachPlugin {
    const NAME: &'static str = "broken";
    const VERSION: &'static str = "1.0.0";
    const PACKS: &'static [sdk::PackInfo] = &[sdk::PackInfo::new("broken/pack")];

    fn load(_resources: &str) -> Result<Self, sdk::Refusal> {
        Ok(RefusingAttachPlugin)
    }

    fn attach_host(
        &self,
        _resources: &str,
    ) -> Result<Option<Box<dyn sdk::PluginHost>>, sdk::Refusal> {
        Err(sdk::Refusal::new("broken host attachment"))
    }
}

struct Echo;

#[test]
fn duplicate_offers_preserve_load_identity_and_release_text_with_the_set() {
    let first = host_plugins::load_plugin(sdk::entry::<Echo>).unwrap();
    let second = host_plugins::load_plugin(sdk::entry::<Echo>).unwrap();
    let rejected = Arc::downgrade(&second.packs()[0].fqn);
    let (set, reports) = PluginSet::builder()
        .with_loaded_plugin(first.clone())
        .with_loaded_plugin(first.clone())
        .with_loaded_plugin(second)
        .build();
    assert_eq!(set.plugins().len(), 2);
    let (slot, winner) = set.pack_plugin("echo").unwrap();
    assert_eq!(slot, 0);
    assert!(Arc::ptr_eq(winner, &first));
    assert!(reports[0].failures().is_empty());
    drop(set);
    assert!(rejected.upgrade().is_none());
    for report in &reports[1..] {
        assert_eq!(report.plugins()[0].name(), "echo");
        let [failure] = report.failures() else {
            panic!("expected a single duplicate refusal");
        };
        assert_eq!(failure.code, ErrorCode::PluginLoadFailed);
        assert_eq!(failure.facts[&ErrorFact::Reason], "pack");
        assert_eq!(failure.facts[&ErrorFact::Name], "acme/echo");
    }
}

impl sdk::Plugin for Echo {
    const NAME: &'static str = "echo";
    const VERSION: &'static str = "1";
    const PACKS: &'static [sdk::PackInfo] = &[sdk::PackInfo::new("acme/echo")
        .description("Echo Pack")
        .help("# Echo Help")];

    fn load(_: &str) -> Result<Self, sdk::Refusal> {
        Ok(Self)
    }

    fn new_pack(&self, _: &str, _: &str) -> Result<Box<dyn sdk::Pack>, sdk::Refusal> {
        Ok(Box::new(Self))
    }

    fn tools(&self, _: &str) -> Vec<sdk::ToolInfo> {
        sdk::Pack::tools(self)
    }

    fn tool_help(&self, _: &str, tool: &str) -> &str {
        if tool == "say" {
            "Echo tool notes."
        } else {
            ""
        }
    }
}

impl sdk::Pack for Echo {
    fn tools(&self) -> Vec<sdk::ToolInfo> {
        vec![sdk::ToolInfo::new(
            "say",
            "Echo greeting.",
            json!({"type":"object","properties":{}}),
        )]
    }

    fn call<'a>(
        &'a self,
        call: sdk::ToolCall<'a>,
    ) -> sdk::BoxFuture<'a, Result<sdk::ToolOutput, sdk::ToolError>> {
        Box::pin(async move {
            let args: Value = serde_json::from_str(call.arguments()).map_err(|_| {
                sdk::ToolError::new(sdk::ToolErrorKind::Other, "invalid echo arguments")
            })?;
            let word = args.get("word").and_then(Value::as_str).unwrap_or("hi");
            Ok(sdk::ToolOutput::trusted(format!("echo:{word}")))
        })
    }
}

struct Unready;

impl sdk::Plugin for Unready {
    const NAME: &'static str = "unready";
    const VERSION: &'static str = "1";
    const PACKS: &'static [sdk::PackInfo] = &[
        sdk::PackInfo::new("acme/down"),
        sdk::PackInfo::new("acme/boom"),
    ];

    fn load(_: &str) -> Result<Self, sdk::Refusal> {
        Ok(Self)
    }

    fn new_pack(&self, pack: &str, _: &str) -> Result<Box<dyn sdk::Pack>, sdk::Refusal> {
        Ok(Box::new(UnreadyPack {
            panic_in_ready: pack == "acme/boom",
        }))
    }
}

struct UnreadyPack {
    panic_in_ready: bool,
}

impl sdk::Pack for UnreadyPack {
    fn tools(&self) -> Vec<sdk::ToolInfo> {
        Vec::new()
    }

    fn prepare(
        &self,
        _: sdk::Preparation,
        _: &str,
    ) -> Option<sdk::BoxFuture<'static, Result<Value, sdk::Refusal>>> {
        let panic_in_ready = self.panic_in_ready;
        Some(Box::pin(async move {
            assert!(!panic_in_ready, "boom in ready");
            Err(sdk::Refusal::new("backend offline"))
        }))
    }

    fn call<'a>(
        &'a self,
        _: sdk::ToolCall<'a>,
    ) -> sdk::BoxFuture<'a, Result<sdk::ToolOutput, sdk::ToolError>> {
        unreachable!()
    }
}

async fn invoke_tool(pack: &Arc<dyn Pack>, tool_id: &str, args: Value) -> Result<String, Error> {
    let id = ToolId::parse(tool_id)?;
    let test_call = TestCall::new(id);
    pack.call(test_call.context(), args)
        .await
        .map(ToolOutput::into_text)
}

#[tokio::test]
async fn standalone_host_shares_plugin_runs_isolates_executions_and_tears_down_in_order() {
    let _owner = TRACE_OWNER.lock().await;
    let _ = SIBLING_TRACE.take_events();
    UNUSED_RUNS.store(0, Ordering::SeqCst);

    let mut load_res = HostResources::new();
    load_res
        .provide("acme/tok", || Some(json!("sec-1")))
        .unwrap();

    let (set, reports) = PluginSet::builder()
        .with_resources(load_res)
        .with_plugin(sdk::entry::<SiblingPlugin>)
        .with_plugin(sdk::entry::<UnusedPlugin>)
        .with_plugin(sdk::entry::<RefusingAttachPlugin>)
        .with_plugin(sdk::entry::<Echo>)
        .build();

    assert_eq!(reports.len(), 4);
    assert!(reports.iter().all(|r| r.failures().is_empty()));

    // Catalog, Pack help, and tool help work before any Host attaches.
    let alpha_cat = set.pack_catalog("acme/alpha").expect("alpha catalog");
    assert_eq!(alpha_cat.tools.len(), 1);
    assert_eq!(alpha_cat.tools[0].name, "ping");
    assert_eq!(
        set.pack_help("acme/alpha").expect("alpha help").as_deref(),
        Some("# Alpha Pack\n")
    );
    assert_eq!(
        set.tool_help("alpha", "ping")
            .expect("alpha ping help")
            .as_deref(),
        Some("# Ping notes")
    );
    let echo_cat = set.pack_catalog("echo").expect("echo catalog");
    assert_eq!(echo_cat.tools.len(), 1);
    assert_eq!(
        set.pack_help("echo").expect("echo help").as_deref(),
        Some("# Echo Help")
    );
    assert_eq!(
        set.tool_help("acme/echo", "say")
            .expect("echo say help")
            .as_deref(),
        Some("Echo tool notes.")
    );

    // Ordinary `attach_with` isolates `RefusingAttachPlugin`'s refusal.
    let mut attach_res = HostResources::new();
    attach_res
        .provide("acme/workspace", || Some(json!("ws-a")))
        .unwrap();
    let attached = set.attach_with(&attach_res);
    assert!(attached.pack_state("broken/pack").unwrap().is_err());
    assert!(attached.pack_state("acme/alpha").unwrap().is_ok());

    // Run 1: two sibling Packs (`acme/alpha` and `acme/beta`) share ONE Plugin run,
    // `UnusedPlugin` starts ZERO runs, and live `HostResources` update per call.
    let flip = Arc::new(AtomicBool::new(false));
    let flip_read = Arc::clone(&flip);
    let mut res1 = HostResources::new();
    res1.provide("acme/res", move || {
        Some(json!(if flip_read.load(Ordering::SeqCst) {
            "v2"
        } else {
            "v1"
        }))
    })
    .unwrap();

    let mut run1 = attached.begin_run(res1);
    let alpha1 = run1.pack("acme/alpha").await.expect("alpha opens");
    let beta1 = run1
        .pack("beta")
        .await
        .expect("beta opens on same Plugin run");
    let echo1 = run1.pack("acme/echo").await.expect("echo Pack opens");
    assert!(run1.pack("broken/pack").await.is_err());
    assert_eq!(UNUSED_RUNS.load(Ordering::SeqCst), 0);

    assert_eq!(
        invoke_tool(&alpha1, "alpha/ping", json!({})).await.unwrap(),
        "cred=sec-1 host=ws-a run=1 call=1 res=v1"
    );
    flip.store(true, Ordering::SeqCst);
    assert_eq!(
        invoke_tool(&beta1, "beta/pong", json!({})).await.unwrap(),
        "cred=sec-1 host=ws-a run=1 call=2 res=v2"
    );
    assert_eq!(
        invoke_tool(&echo1, "echo/say", json!({"word": "ok"}))
            .await
            .unwrap(),
        "echo:ok"
    );

    // Run 2 on the SAME attachment gets its own isolated Plugin run (`run=2`, `call=1`).
    let mut run2 = attached.begin_run(HostResources::new());
    let alpha2 = run2.pack("acme/alpha").await.expect("alpha2 opens");
    assert_eq!(
        invoke_tool(&alpha2, "alpha/ping", json!({})).await.unwrap(),
        "cred=sec-1 host=ws-a run=2 call=1 res=none"
    );

    // Cancellation: dropping an in-flight parked C tool call cancels and drops its future.
    let cancels_before = SIBLING_TRACE.call_drops.load(Ordering::SeqCst);
    {
        let id = ToolId::parse("alpha/park").unwrap();
        let test_call = TestCall::new(id);
        let mut fut = alpha1.call(test_call.context(), json!({}));
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        assert!(fut.as_mut().poll(&mut cx).is_pending());
    }
    assert_eq!(
        SIBLING_TRACE.call_drops.load(Ordering::SeqCst),
        cancels_before + 1
    );

    // Drop runs, Packs, attachment, and set in order and verify teardown sequence.
    drop(alpha2);
    drop(run2);
    drop(alpha1);
    drop(beta1);
    drop(echo1);
    drop(run1);
    drop(attached);
    drop(set);

    let events = SIBLING_TRACE.take_events();
    let idx = |needle: &str| {
        events
            .iter()
            .position(|e| e == needle)
            .unwrap_or_else(|| panic!("missing `{needle}` in {events:?}"))
    };
    assert!(idx("plugin_load:sec-1") < idx("host_attach:ws-a"));
    assert!(idx("host_attach:ws-a") < idx("run_begin:ws-a:1"));
    assert!(idx("pack_delete:acme/alpha") < idx("run_end:ws-a:1"));
    assert!(idx("pack_delete:acme/beta") < idx("run_end:ws-a:1"));
    assert!(idx("run_end:ws-a:1") < idx("host_detach:ws-a"));
    assert!(idx("run_end:ws-a:2") < idx("host_detach:ws-a"));
    assert!(idx("host_detach:ws-a") < idx("plugin_unload"));
}

#[tokio::test]
async fn selected_attachment_validates_settings_and_fails_atomically_without_leaking_hosts() {
    let _owner = TRACE_OWNER.lock().await;
    let (set, _) = PluginSet::builder()
        .with_plugin(sdk::entry::<SiblingPlugin>)
        .with_plugin(sdk::entry::<UnusedPlugin>)
        .with_plugin(sdk::entry::<Echo>)
        .build();

    // Unknown Plugin name is rejected.
    let unknown = ["missing".to_owned()];
    assert!(
        set.attach_selected(&unknown, &HostResources::new())
            .is_err()
    );

    // Atomic rollback: `siblings` attaches first, then `unused` refuses;
    // `siblings` must be detached before `attach_selected` returns `Err`.
    let detaches_before = SIBLING_TRACE.detaches.load(Ordering::SeqCst);
    let attaches_before = SIBLING_TRACE.attaches.load(Ordering::SeqCst);
    let atomic_fail = ["siblings".to_owned(), "unused".to_owned()];
    let mut fail_res = HostResources::new();
    fail_res
        .provide("acme/workspace", || Some(json!("rollback")))
        .unwrap();
    fail_res.provide("acme/fail", || Some(json!(true))).unwrap();
    assert!(set.attach_selected(&atomic_fail, &fail_res).is_err());
    assert_eq!(
        SIBLING_TRACE.attaches.load(Ordering::SeqCst),
        attaches_before + 1
    );
    assert_eq!(
        SIBLING_TRACE.detaches.load(Ordering::SeqCst),
        detaches_before + 1
    );

    // Selecting only `siblings` hides `other/unused` and `acme/echo`.
    let only_siblings = ["siblings".to_owned()];
    let mut sel_res = HostResources::new();
    sel_res
        .provide("acme/workspace", || Some(json!("ws-sel")))
        .unwrap();
    let selected = set
        .attach_selected(&only_siblings, &sel_res)
        .expect("valid selection attaches");
    let fqns: Vec<&str> = selected.packs().map(|d| d.fqn.as_ref()).collect();
    assert_eq!(fqns, ["acme/alpha", "acme/beta"]);

    let mut run = selected.begin_run(HostResources::new());
    assert_eq!(
        run.pack("other/unused").await.err().unwrap().code,
        ErrorCode::NotFound
    );
    assert_eq!(
        run.pack("acme/echo").await.err().unwrap().code,
        ErrorCode::NotFound
    );
    let alpha = run.pack("acme/alpha").await.expect("selected Pack opens");
    let text = invoke_tool(&alpha, "alpha/ping", json!({})).await.unwrap();
    assert!(text.contains("host=ws-sel"));
}

#[tokio::test]
async fn preloaded_plugin_keeps_its_load_env_and_readiness_failures_are_isolated() {
    let _owner = TRACE_OWNER.lock().await;
    let mut pre_res = HostResources::new();
    pre_res.provide("acme/tok", || Some(json!("orig"))).unwrap();
    let preloaded = host_plugins::load_plugin_with(sdk::entry::<SiblingPlugin>, &pre_res).unwrap();
    let mut set_res = HostResources::new();
    set_res
        .provide("acme/tok", || Some(json!("newer")))
        .unwrap();
    let (shared_set, shared_reports) = PluginSet::builder()
        .with_loaded_plugin(preloaded)
        .with_resources(set_res)
        .build();
    assert_eq!(shared_set.plugins().len(), 1);
    assert!(shared_reports[0].failures().is_empty());
    let mut run = shared_set.attach().begin_run(HostResources::new());
    let alpha = run.pack("acme/alpha").await.expect("preloaded Pack opens");
    let text = invoke_tool(&alpha, "alpha/ping", json!({})).await.unwrap();
    assert!(text.contains("cred=orig"), "{text}");

    let id = ToolId::parse("alpha/ping").unwrap();
    let c1 = TestCall::new(id.clone());
    let c2 = TestCall::new(id.clone());
    assert!(
        TestCall::new(id)
            .context()
            .with_resources(r#"["not-an-object"]"#)
            .is_err()
    );
    let cx1 = c1
        .context()
        .with_resources(r#"{"acme/res":"perm-A"}"#)
        .unwrap();
    let cx2 = c2
        .context()
        .with_resources(r#"{"acme/res":"perm-B"}"#)
        .unwrap();
    let (r1, r2) = tokio::join!(alpha.call(cx1, json!({})), alpha.call(cx2, json!({})));
    assert!(r1.unwrap().into_text().contains("res=perm-A"));
    assert!(r2.unwrap().into_text().contains("res=perm-B"));
    drop(alpha);
    drop(run);

    let (set, _) = PluginSet::builder()
        .with_plugin(sdk::entry::<Unready>)
        .build();
    let attached = set.attach();
    let mut run = attached.begin_run(HostResources::new());
    let down_err = run.pack("acme/down").await.err().expect("ready fails");
    assert!(down_err.message.contains("backend offline"));
    let boom_err = run
        .pack("acme/boom")
        .await
        .err()
        .expect("ready panic caught");
    assert!(
        boom_err
            .message
            .contains("the Pack panicked during preparation")
    );
    assert!(!boom_err.message.contains("boom in ready"));
}

#[tokio::test]
async fn attach_reads_resources_once_and_restore_never_calls_live_readers() {
    let _owner = TRACE_OWNER.lock().await;

    let (set, _) = PluginSet::builder()
        .with_plugin(runvil_plugin_sdk::entry::<SiblingPlugin>)
        .with_plugin(runvil_plugin_sdk::entry::<UnusedPlugin>)
        .build();
    let reads = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&reads);
    let mut res = HostResources::new();
    res.provide("acme/res", move || {
        let n = count.fetch_add(1, Ordering::SeqCst) + 1;
        Some(json!(format!("snap-{n}")))
    })
    .unwrap();
    let _attached = set.attach_with(&res);
    assert_eq!(reads.load(Ordering::SeqCst), 1);

    // Restore on a run backed by a panicking reader must succeed without calling it.
    let mut panic_res = HostResources::new();
    panic_res
        .provide("acme/res", || -> Option<Value> {
            panic!("restore must never read live resources");
        })
        .unwrap();
    let attached = set.attach();
    let mut run = attached.begin_run(panic_res);
    let restored = run.restore_pack("acme/alpha", &[], &json!({}));
    let restored_pack = match restored {
        Ok(pack) => pack,
        Err(error) => panic!("restore must not call live readers: {error}"),
    };
    assert!(restored_pack.ready().await.is_ok());

    // A panicking reader during attach_with fails every slot without calling Plugins.
    let mut panic_attach = HostResources::new();
    panic_attach
        .provide("acme/res", || -> Option<Value> {
            panic!("attach reader exploded");
        })
        .unwrap();
    let failed_attach = set.attach_with(&panic_attach);
    assert!(failed_attach.pack_state("acme/alpha").unwrap().is_err());
    assert!(failed_attach.pack_state("acme/beta").unwrap().is_err());
}
