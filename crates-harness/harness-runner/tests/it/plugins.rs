//! Real linked Plugins crossing the loader, Host and execution boundaries.

use std::cell::RefCell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use harness_runner::recorder::MemoryRecorder;
use harness_runner::{
    FindTextPrompt, Harness, HelpScope, Host, HostResources, LiveServices, PluginSet, RunSetup,
    help,
};
use runvil_engine::Prompt;
use runvil_engine::vfs::{MemoryBackend, Origin, VfsRef};
use runvil_plugin::{Approval, PermissionRequest};
use runvil_plugin_sdk as sdk;
use runvil_types::{Error, ErrorCode, ErrorFact, PackId};
use serde_json::json;
use tokio::sync::Notify;

use crate::support::Unused;

const BOTH: &str = "---\nname: check\ndescription: d\nrunvil: 0\nuses: [acme/left, acme/right]\n---\n\n\
    ## Only\n\n```lua\nlocal l = tools.call('left/read', {})\n\
    local r = tools.call('right/read', {})\nassert(l == r)\nreturn l\n```\n";
const PLAIN: &str = "---\nname: check\ndescription: d\nrunvil: 0\n---\n\n\
    ## Only\n\n```lua\nreturn 'ok'\n```\n";

#[derive(Default)]
struct Counts {
    questions: usize,
    reads: usize,
    search: bool,
    loads: usize,
    load_inputs: Vec<String>,
    teardown: Vec<&'static str>,
    catalogs: usize,
    notes: usize,
    attaches: usize,
    begins: usize,
    packs: Vec<(String, String)>,
    renders: usize,
    deletes: usize,
    ends: usize,
    detaches: usize,
    unloads: usize,
    refuse: &'static str,
    gate: Option<Arc<Notify>>,
}

type Trace = Arc<Mutex<Counts>>;

// A linked entry has no user argument. Only load reads this test-local
// fixture; callbacks and teardown use the state of that individual load.
thread_local! {
    static NEXT: RefCell<std::sync::Weak<Mutex<Counts>>> = const { RefCell::new(std::sync::Weak::new()) };
}

fn trace() -> Trace {
    let trace = Trace::default();
    NEXT.replace(Arc::downgrade(&trace));
    trace
}

struct Fixture<const EMPTY: bool>(Trace);
struct Attached(Trace, usize);
struct Execution(Trace, String);
struct Instance(Trace, String);

fn schemas() -> Vec<sdk::ToolInfo> {
    vec![sdk::ToolInfo::new(
        "read",
        "Read the execution id.",
        json!({"type":"object"}),
    )]
}

impl<const EMPTY: bool> sdk::Plugin for Fixture<EMPTY> {
    const NAME: &'static str = if EMPTY { "empty" } else { "pair" };
    const VERSION: &'static str = "1";
    const PACKS: &'static [sdk::PackInfo] = if EMPTY {
        &[]
    } else {
        &[
            sdk::PackInfo::new("acme/left").help("# Left capabilities"),
            sdk::PackInfo::new("acme/right"),
        ]
    };

    fn load(resources: &str) -> Result<Self, sdk::Refusal> {
        let trace = NEXT
            .with_borrow(std::sync::Weak::upgrade)
            .ok_or_else(|| sdk::Refusal::new("missing fixture trace"))?;
        trace.lock().unwrap().load_inputs.push(resources.to_owned());
        trace.lock().unwrap().loads += 1;
        Ok(Self(trace))
    }

    fn attach_host(
        &self,
        _resources: &str,
    ) -> Result<Option<Box<dyn sdk::PluginHost>>, sdk::Refusal> {
        let mut counts = self.0.lock().unwrap();
        counts.attaches += 1;
        if counts.refuse == "attach" {
            return Err(sdk::Refusal::new("attachment denied"));
        }
        Ok(Some(Box::new(Attached(
            Arc::clone(&self.0),
            counts.attaches,
        ))))
    }

    fn tools(&self, pack: &str) -> Vec<sdk::ToolInfo> {
        if pack == "acme/left" {
            self.0.lock().unwrap().catalogs += 1;
        }
        schemas()
    }

    fn tool_help(&self, pack: &str, tool: &str) -> &'static str {
        if pack == "acme/left" && tool == "read" {
            self.0.lock().unwrap().notes += 1;
        }
        "Each execution gets its own id."
    }
}

impl sdk::PluginHost for Attached {
    fn begin_run(&self, _resources: &str) -> Result<Box<dyn sdk::PluginRun>, sdk::Refusal> {
        let mut counts = self.0.lock().unwrap();
        counts.begins += 1;
        if counts.refuse == "begin" {
            return Err(sdk::Refusal::new("execution denied"));
        }
        Ok(Box::new(Execution(
            Arc::clone(&self.0),
            format!("{}:{}", self.1, counts.begins),
        )))
    }
}

impl sdk::PluginRun for Execution {
    fn new_pack(&self, pack: &str, _resources: &str) -> Result<Box<dyn sdk::Pack>, sdk::Refusal> {
        let mut counts = self.0.lock().unwrap();
        if counts.refuse == pack {
            return Err(sdk::Refusal::new("Pack denied"));
        }
        counts.packs.push((self.1.clone(), pack.to_owned()));
        Ok(Box::new(Instance(Arc::clone(&self.0), self.1.clone())))
    }
}

impl sdk::Pack for Instance {
    fn tools(&self) -> Vec<sdk::ToolInfo> {
        schemas()
    }

    fn call<'a>(
        &'a self,
        call: sdk::ToolCall<'a>,
    ) -> sdk::BoxFuture<'a, Result<sdk::ToolOutput, sdk::ToolError>> {
        Box::pin(async move {
            if self.0.lock().unwrap().search {
                call.request_permission(|| {
                    self.0.lock().unwrap().questions += 1;
                    sdk::PermissionRequest::new("files.search", "/project/src")
                        .detail("Text to find", "TODO")
                        .detail("Files to include", "*.rs")
                        .detail("Include subfolders", "Yes")
                })
                .await?;
                let bytes = call.read("/project/src/main.rs").await.map_err(|error| {
                    sdk::ToolError::new(sdk::ToolErrorKind::Other, error.text())
                })?;
                call.emit("1 file searched\n");
                return Ok(sdk::ToolOutput::trusted(String::from_utf8_lossy(&bytes)));
            }
            let gate = self.0.lock().unwrap().gate.clone();
            if let Some(gate) = gate {
                gate.notified().await;
            }
            Ok(sdk::ToolOutput::trusted(format!(
                "{}:{}",
                self.1,
                call.resources()
            )))
        })
    }

    fn render(
        &self,
        _: &sdk::RenderContext<'_>,
        offered: Vec<sdk::ToolInfo>,
    ) -> Result<Vec<sdk::ToolInfo>, sdk::Refusal> {
        self.0.lock().unwrap().renders += 1;
        Ok(offered)
    }
}

impl<const EMPTY: bool> Drop for Fixture<EMPTY> {
    fn drop(&mut self) {
        let mut counts = self.0.lock().unwrap();
        counts.unloads += 1;
        counts.teardown.push("unload");
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        let mut counts = self.0.lock().unwrap();
        counts.detaches += 1;
        counts.teardown.push("detach");
    }
}

impl Drop for Execution {
    fn drop(&mut self) {
        let mut counts = self.0.lock().unwrap();
        counts.ends += 1;
        counts.teardown.push("end");
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        let mut counts = self.0.lock().unwrap();
        counts.deletes += 1;
        counts.teardown.push("delete");
    }
}

fn resources(value: &'static str) -> HostResources {
    let mut resources = HostResources::new();
    resources
        .provide("tests/value", move || Some(json!(value)))
        .unwrap();
    resources
}

fn host(set: &Arc<PluginSet>) -> Arc<Host> {
    Host::from_plugins(Arc::clone(set))
        .with_prompts(FindTextPrompt::new("check.md", BOTH))
        .with_resources(resources("default"))
        .build()
}

fn setup() -> RunSetup {
    RunSetup::new(
        Arc::new(MemoryRecorder::new()),
        Arc::new(Unused),
        Arc::new(Unused),
    )
}

async fn execute(host: &Arc<Host>, prompt: &Arc<Prompt>, setup: RunSetup) -> Result<String, Error> {
    Harness::new(Arc::clone(host), Arc::clone(prompt), setup)
        .run()
        .await
        .unwrap()
        .result
}

#[test]
fn linked_installation_runs_at_build_once_for_the_shared_set() {
    let t = trace();
    let builder = PluginSet::builder().with_plugin(sdk::entry::<Fixture<true>>);
    assert_eq!(t.lock().unwrap().loads, 0);
    let (set, _) = builder.build();
    assert_eq!(t.lock().unwrap().loads, 1);
    let _hosts = [host(&set), host(&set)];
    assert_eq!(t.lock().unwrap().loads, 1);
}

fn search_files(counts: &Trace) -> VfsRef {
    let trace = Arc::clone(counts);
    let files = VfsRef::builder()
        .mount("/project/src", MemoryBackend::new())
        .on_op(move |_| trace.lock().unwrap().reads += 1)
        .build();
    files
        .acquire(Origin::new("seed"))
        .unwrap()
        .write("/project/src/main.rs", b"TODO")
        .unwrap();
    let mut counts = counts.lock().unwrap();
    counts.search = true;
    counts.reads = 0;
    files
}

#[tokio::test]
async fn linked_review_is_optional_and_output_tracks_the_live_call() {
    let counts = trace();
    let files = search_files(&counts);
    let (set, _) = PluginSet::builder()
        .with_plugin(sdk::entry::<Fixture<false>>)
        .build();
    let h = host(&set);
    let prompt = h.parse("check.md").unwrap();
    let output = Arc::new(Mutex::new(Vec::new()));
    let display = |setup: RunSetup| {
        let output = Arc::clone(&output);
        setup.tool_output(move |id, text| output.lock().unwrap().push((id, text.to_owned())))
    };
    let plain = execute(&h, &prompt, display(setup().vfs(files.clone())))
        .await
        .unwrap();
    assert_eq!(plain, "TODO");
    assert_eq!(counts.lock().unwrap().questions, 0);
    assert_eq!(counts.lock().unwrap().reads, 2);
    assert_eq!(output.lock().unwrap().len(), 2);
    output.lock().unwrap().clear();
    let denied = setup()
        .vfs(files.clone())
        .tool_approval(|_, _, _, _| async { Approval::Deny });
    assert!(execute(&h, &prompt, denied).await.is_err());
    assert_eq!(counts.lock().unwrap().reads, 2);
    let reviews = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&reviews);
    let allowed = display(setup().vfs(files)).tool_approval(move |id, tool, origin, request| {
        assert_eq!(origin.caller(), runvil_types::ToolCaller::Script);
        assert_eq!(
            request,
            PermissionRequest::new("files.search", "/project/src")
                .detail("Text to find", "TODO")
                .detail("Files to include", "*.rs")
                .detail("Include subfolders", "Yes")
        );
        seen.lock().unwrap().push((id, tool.to_string()));
        async { Approval::AllowOnce }
    });
    let result = execute(&h, &prompt, allowed).await.unwrap();
    assert_eq!(result, plain);
    assert_eq!(counts.lock().unwrap().reads, 4);
    assert_eq!(counts.lock().unwrap().questions, 3);
    let reviews = reviews.lock().unwrap();
    assert_eq!(reviews.len(), 2);
    assert_ne!(reviews[0].0, reviews[1].0);
    assert_eq!(reviews[0].1, "left/read");
    assert_eq!(reviews[1].1, "right/read");
    assert_eq!(
        *output.lock().unwrap(),
        [
            (reviews[0].0, "1 file searched\n".to_owned()),
            (reviews[1].0, "1 file searched\n".to_owned()),
        ]
    );
}

#[tokio::test]
async fn cancellation_expiry_and_reviewer_loss_close_each_reply() {
    let counts = trace();
    let files = search_files(&counts);
    let (set, _) = PluginSet::builder()
        .with_plugin(sdk::entry::<Fixture<false>>)
        .build();
    let h = host(&set);
    let prompt = h.parse("check.md").unwrap();
    let (send, mut replies) = tokio::sync::mpsc::unbounded_channel();
    let pending = setup().vfs(files.clone()).tool_approval(move |_, _, _, _| {
        let (reply, receive) = tokio::sync::oneshot::channel();
        send.send(reply).unwrap();
        async { receive.await.unwrap_or(Approval::Deny) }
    });
    let run = Harness::new(Arc::clone(&h), Arc::clone(&prompt), pending);
    let control = run.control();
    let (report, late) = tokio::join!(run.run(), async {
        let reply = replies.recv().await.unwrap();
        control.cancel();
        reply
    });
    assert!(report.unwrap().result.is_err());
    assert!(late.send(Approval::AllowOnce).is_err());
    for expired in [false, true] {
        let review = setup()
            .vfs(files.clone())
            .tool_approval(move |_, _, _, _| async move {
                let (reply, receive) = tokio::sync::oneshot::channel();
                if expired {
                    let result = tokio::time::timeout(std::time::Duration::ZERO, receive).await;
                    assert!(result.is_err());
                    assert!(reply.send(Approval::AllowOnce).is_err());
                    Approval::Deny
                } else {
                    drop(reply);
                    receive.await.unwrap_or(Approval::Deny)
                }
            });
        assert!(execute(&h, &prompt, review).await.is_err());
    }
    assert_eq!(counts.lock().unwrap().questions, 3);
    assert_eq!(counts.lock().unwrap().reads, 0);
}

#[tokio::test]
async fn model_calls_use_the_same_review_mode_and_file_policy() {
    let counts = trace();
    let files = search_files(&counts);
    let (set, _) = PluginSet::builder()
        .with_plugin(sdk::entry::<Fixture<false>>)
        .build();
    let source = "---\nname: check\ndescription: d\nrunvil: 0\n---\n\n\
        ## Only\n\n```lua\ntools.offer('left')\ncontext:user('search')\nmodels.loop()\nreturn 'ok'\n```\n";
    for enabled in [false, true] {
        let broker = crate::scripted::ScriptedBroker::new(|index, _| {
            Box::pin(async move {
                if index > 0 {
                    return crate::scripted::reply("done");
                }
                let call = runvil_types::ToolCall::from_parts("one", "left_read", json!({}))?;
                runvil_context::InferenceResponse::tool_calls(crate::scripted::MODEL, vec![call])
            })
        });
        let mut setup = crate::harness::setup(Arc::new(MemoryRecorder::new()), broker)
            .vfs(files.clone())
            .tool_output(|_, _| {});
        if enabled {
            setup = setup.tool_approval(|_, tool, origin, _| {
                assert_eq!(tool.to_string(), "left/read");
                assert_eq!(origin.caller(), runvil_types::ToolCaller::Model);
                async { Approval::AllowOnce }
            });
        }
        let report = crate::harness::launch(host(&set), source, setup)
            .run()
            .await
            .unwrap();
        assert_eq!(report.result.unwrap(), "ok");
        assert_eq!(counts.lock().unwrap().questions, usize::from(enabled));
        assert_eq!(counts.lock().unwrap().reads, 1 + usize::from(enabled));
    }
}

#[derive(Default)]
struct Preparations(Mutex<Vec<Vec<String>>>);

impl LiveServices for Preparations {
    fn prepare_render(&self, packs: &[PackId]) -> Result<(), Error> {
        self.0
            .lock()
            .unwrap()
            .push(packs.iter().map(ToString::to_string).collect());
        Ok(())
    }
}

#[tokio::test]
async fn each_live_render_prepares_only_its_offered_packs() {
    let counts = trace();
    let (set, _) = PluginSet::builder()
        .with_plugin(sdk::entry::<Fixture<false>>)
        .build();
    let source = "---\nname: check\ndescription: d\nrunvil: 0\n---\n\n\
        ## First\n\n```lua\ntools.offer('left')\ncontext:user('first')\nmodels.loop()\n```\n\n\
        ## Second\n\n```lua\ntools.offer_dynamic('right')\ncontext:user('second')\nmodels.loop()\nreturn 'ok'\n```\n";
    let seen = Arc::new(Preparations::default());
    let setup = crate::harness::setup(
        Arc::new(MemoryRecorder::new()),
        crate::scripted::ScriptedBroker::replying(),
    )
    .live_services(seen.clone());
    let report = crate::harness::launch(host(&set), source, setup)
        .run()
        .await
        .unwrap();
    assert_eq!(report.result.unwrap(), "ok");
    assert_eq!(*seen.0.lock().unwrap(), [["left"], ["right"]]);
    assert_eq!(counts.lock().unwrap().renders, 2);
}

#[tokio::test]
async fn two_hosts_share_one_load_and_each_execution_shares_one_run_between_two_packs() {
    let t = trace();
    let (set, reports) = PluginSet::builder()
        .with_plugin(sdk::entry::<Fixture<false>>)
        .build();
    drop(reports);
    let a = host(&set);
    let b = host(&set);
    assert!(a.plugin_reports().is_empty());
    let prompt = a.parse("check.md").unwrap();
    let mut edited = a.resources().clone();
    edited.set("tests/value", || Some(json!("first"))).unwrap();
    let first = setup().resources(edited).has_user(true);
    {
        let gate = Arc::new(Notify::new());
        t.lock().unwrap().gate = Some(Arc::clone(&gate));
        let mut one = std::pin::pin!(execute(&a, &prompt, first));
        let mut two = std::pin::pin!(execute(
            &a,
            &prompt,
            setup().resources(HostResources::new())
        ));
        assert!(futures_util::poll!(&mut one).is_pending());
        assert!(futures_util::poll!(&mut two).is_pending());
        {
            let mut c = t.lock().unwrap();
            assert_eq!((c.begins, c.packs.len(), c.ends), (2, 4, 0));
            c.gate = None;
        }
        gate.notify_waiters();
        assert_eq!(one.await.unwrap(), r#"1:1:{"tests/value":"first"}"#);
        assert_eq!(two.await.unwrap(), "1:2:{}");
    }
    assert_eq!(
        execute(&a, &prompt, setup()).await.unwrap(),
        r#"1:3:{"tests/value":"default"}"#
    );
    assert_eq!(
        execute(&b, &prompt, setup()).await.unwrap(),
        r#"2:4:{"tests/value":"default"}"#
    );
    drop(b);
    assert_eq!(t.lock().unwrap().detaches, 1);
    drop(set);
    assert_eq!(t.lock().unwrap().unloads, 0);
    drop(a);
    let c = t.lock().unwrap();
    assert_eq!((c.loads, c.attaches, c.begins, c.packs.len()), (1, 2, 4, 8));
    for run in ["1:1", "1:2", "1:3", "2:4"] {
        let mut names: Vec<_> = c
            .packs
            .iter()
            .filter(|(id, _)| id == run)
            .map(|(_, name)| name.as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["acme/left", "acme/right"], "{run}");
    }
    assert_eq!((c.deletes, c.ends, c.detaches, c.unloads), (8, 4, 2, 1));
}

#[test]
fn selected_views_preserve_load_identity_without_reintroducing_excluded_plugins() {
    let pair = trace();
    let (original, _) = PluginSet::builder()
        .with_resources(resources("original"))
        .with_plugin(sdk::entry::<Fixture<false>>)
        .build();
    let empty = trace();
    let (set, _) = PluginSet::builder()
        .with_resources(resources("fresh"))
        .with_plugin(sdk::entry::<Fixture<true>>)
        .with_loaded_plugin(Arc::clone(&original.plugins()[0]))
        .build();
    assert_eq!(
        pair.lock().unwrap().load_inputs,
        [r#"{"tests/value":"original"}"#]
    );
    assert_eq!(
        empty.lock().unwrap().load_inputs,
        [r#"{"tests/value":"fresh"}"#]
    );
    let only_pair = ["pair".to_owned()];
    let only_empty = ["empty".to_owned()];
    let selected = set.attach_selected(&only_pair, set.resources()).unwrap();
    let view = selected.plugin_set();
    assert_eq!(view.plugins().len(), 1);
    assert_eq!(view.pack_plugin("left").unwrap().0, 1);
    assert_eq!(view.plugin_slots().next().unwrap().0, 1);
    assert!(view.attach_selected(&only_empty, view.resources()).is_err());
    let nested = view.attach_selected(&only_pair, view.resources()).unwrap();
    assert_eq!(nested.plugin_set().pack_plugin("right").unwrap().0, 1);
    let first = Host::from_plugins(Arc::clone(view)).build();
    let second = Host::from_plugins(Arc::clone(&set))
        .build_selected(&only_empty)
        .unwrap();
    assert_eq!(first.packs().count(), 4);
    assert_eq!(second.packs().count(), 2);
    assert_eq!(empty.lock().unwrap().attaches, 1);
    assert_eq!(pair.lock().unwrap().attaches, 3);

    pair.lock().unwrap().refuse = "attach";
    let both = ["empty".to_owned(), "pair".to_owned()];
    assert!(Host::from_plugins(set).build_selected(&both).is_err());
    assert_eq!(empty.lock().unwrap().detaches, 1);
    let (ambiguous, _) = PluginSet::builder()
        .with_plugin(sdk::entry::<Fixture<true>>)
        .with_plugin(sdk::entry::<Fixture<true>>)
        .build();
    assert!(
        Host::from_plugins(ambiguous)
            .build_selected(&only_empty)
            .is_err()
    );
}

#[tokio::test]
async fn a_retained_pack_releases_its_owners_in_order_on_the_last_worker_drop() {
    let counts = trace();
    let (set, _) = PluginSet::builder()
        .with_plugin(sdk::entry::<Fixture<false>>)
        .build();
    let mut run = set.attach().begin_run(HostResources::new());
    let pack = run.pack("left").await.unwrap();
    drop(set);
    drop(run);
    assert!(counts.lock().unwrap().teardown.is_empty());
    tokio::spawn(async move { drop(pack) }).await.unwrap();
    assert_eq!(
        counts.lock().unwrap().teardown,
        ["delete", "end", "detach", "unload"]
    );
}

#[test]
fn help_queries_each_catalog_and_named_note_once_per_request() {
    for standalone in [false, true] {
        let counts = trace();
        let entry = sdk::entry::<Fixture<false>>;
        let builder = PluginSet::builder();
        let builder = if standalone {
            let plugin = host_plugins::load_plugin(entry).unwrap();
            builder.with_loaded_plugin(plugin)
        } else {
            builder.with_plugin(entry)
        };
        let (set, _) = builder.build();
        let tool = HelpScope::Topic("left/read");
        let pack = HelpScope::Topic("left");
        for scopes in [
            &[][..],
            &[HelpScope::Topic("plugins")],
            &[pack],
            &[HelpScope::All],
            &[tool, tool],
            &[tool, pack, HelpScope::Index, HelpScope::All],
        ] {
            let text = help(&set, scopes).unwrap();
            if scopes.is_empty() {
                assert!(text.contains("`plugins`"));
            } else {
                assert!(text.contains("`left/read`"));
            }
            let mut c = counts.lock().unwrap();
            let actual = (
                std::mem::take(&mut c.catalogs),
                std::mem::take(&mut c.notes),
            );
            drop(c);
            assert_eq!(actual, (1, 1), "{scopes:?}, standalone={standalone}");
        }
    }
}

#[test]
fn help_uses_the_load_even_when_packs_would_refuse_and_reports_do_not_delay_unload() {
    let t = trace();
    t.lock().unwrap().refuse = "acme/left";
    let (set, reports) = PluginSet::builder()
        .with_plugin(sdk::entry::<Fixture<false>>)
        .build();
    assert!(
        help(&set, &["plugins".into()])
            .unwrap()
            .contains("`left/read`")
    );
    let pack = help(&set, &[HelpScope::Topic("left")]).unwrap();
    assert!(pack.contains("Left capabilities") && pack.contains("Read the execution id."));
    let tool = help(&set, &[HelpScope::Topic("left/read")]).unwrap();
    assert!(tool.contains("Each execution gets its own id.") && tool.contains("Input schema:"));
    drop(set);
    let c = t.lock().unwrap();
    assert_eq!(
        (c.attaches, c.begins, c.packs.len(), c.renders),
        (0, 0, 0, 0)
    );
    assert_eq!(c.unloads, 1);
    assert_eq!(reports[0].plugins()[0].name(), "pair");
}

#[tokio::test]
async fn dropping_a_pending_run_releases_only_its_host_and_its_packs() {
    let t = trace();
    let (original, _) = PluginSet::builder()
        .with_plugin(sdk::entry::<Fixture<false>>)
        .build();
    let plugin = &original.plugins()[0];
    let (set, reports) = PluginSet::builder()
        .with_loaded_plugin(Arc::clone(plugin))
        .with_loaded_plugin(Arc::clone(plugin))
        .build();
    assert_eq!(reports[1].failures().len(), 2);
    assert_eq!(set.plugins().len(), 1);
    let a = host(&set);
    let b = host(&set);
    let retained = a
        .packs()
        .find(|p| p.fqn.as_ref() == "acme/left")
        .unwrap()
        .clone();
    assert!(Arc::ptr_eq(&retained.fqn, &plugin.packs()[0].fqn));
    let name = Arc::downgrade(&retained.fqn);
    let prompt = a.parse("check.md").unwrap();
    drop(original);
    drop(set);
    t.lock().unwrap().gate = Some(Arc::new(Notify::new()));
    let mut pending = Box::pin(Harness::new(a, Arc::clone(&prompt), setup()).run());
    assert!(futures_util::poll!(&mut pending).is_pending());
    drop(pending);
    {
        let mut c = t.lock().unwrap();
        assert_eq!((c.deletes, c.ends, c.detaches, c.unloads), (2, 1, 1, 0));
        c.gate = None;
    }
    assert!(execute(&b, &prompt, setup()).await.is_ok());
    drop(b);
    let c = t.lock().unwrap();
    assert_eq!((c.deletes, c.ends, c.detaches, c.unloads), (4, 2, 2, 1));
    assert_eq!(retained.fqn.as_ref(), "acme/left");
    drop(retained);
    assert!(name.upgrade().is_none());
}

#[tokio::test]
async fn zero_pack_load_survives_a_gap_and_reused_load_resolves_at_a_different_slot() {
    let t = trace();
    let (original, _) = PluginSet::builder()
        .with_plugin(sdk::entry::<Fixture<false>>)
        .build();
    let (set, _) = PluginSet::builder()
        .with_plugin(sdk::entry::<Fixture<true>>)
        .with_loaded_plugin(Arc::clone(&original.plugins()[0]))
        .build();
    assert!(Arc::ptr_eq(&original.plugins()[0], &set.plugins()[1]));
    drop(original);
    drop(host(&set));
    assert_eq!(t.lock().unwrap().unloads, 0);
    let h = host(&set);
    let prompt = h.parse("check.md").unwrap();
    assert!(
        execute(&h, &prompt, setup())
            .await
            .unwrap()
            .starts_with("4:1:")
    );
    drop(h);
    drop(set);
    let c = t.lock().unwrap();
    assert_eq!((c.loads, c.attaches, c.begins, c.packs.len()), (2, 4, 1, 2));
    assert_eq!((c.deletes, c.ends, c.detaches, c.unloads), (2, 1, 4, 2));
}

#[tokio::test]
async fn raw_version_failure_precedes_recording_discovery_and_pack_preparation() {
    let t = trace();
    let (set, _) = PluginSet::builder()
        .with_plugin(sdk::entry::<Fixture<false>>)
        .build();
    let recorder = Arc::new(crate::support::FailingRecorder::never_failing());
    let broker = crate::scripted::ScriptedBroker::replying();
    let listings = broker.listings();
    let setup = crate::harness::setup(recorder.clone(), broker);
    let source = BOTH.replace("runvil: 0", "runvil: 42");
    let prompt = Prompt::parse(&|_: &str| Ok(source.clone()), "check.md").unwrap();
    let error = Harness::new(host(&set), Arc::new(prompt), setup)
        .run()
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::UnsupportedVersion);
    assert!(!error.facts.contains_key(&ErrorFact::Run));
    assert_eq!(recorder.calls(), 0);
    assert_eq!(listings.load(Ordering::SeqCst), 0);
    let counts = t.lock().unwrap();
    assert_eq!((counts.begins, counts.packs.len()), (0, 0));
}

#[tokio::test]
async fn refusals_are_local_to_one_host_one_execution_or_one_pack() {
    let t = trace();
    let (set, _) = PluginSet::builder()
        .with_plugin(sdk::entry::<Fixture<false>>)
        .build();
    t.lock().unwrap().refuse = "attach";
    let denied = host(&set);
    t.lock().unwrap().refuse = "begin";
    let h = host(&set);
    let error = denied.parse("check.md").unwrap_err();
    assert_eq!(error.code, ErrorCode::RequirementsUnmet);
    assert_eq!(error.facts[&ErrorFact::Reason], "packs_unavailable");
    assert_eq!(error.message.matches("attachment denied").count(), 2);
    let prompt = h.parse("check.md").unwrap();
    let error = execute(&h, &prompt, setup()).await.unwrap_err();
    assert_eq!(error.message.matches("execution denied").count(), 2);
    assert_eq!(error.facts[&ErrorFact::Reason], "packs_unavailable");
    assert_eq!(t.lock().unwrap().begins, 1);
    t.lock().unwrap().refuse = "acme/left";
    let error = execute(&h, &prompt, setup()).await.unwrap_err();
    assert!(error.message.contains("Pack denied"));
    t.lock().unwrap().refuse = "";
    assert!(execute(&h, &prompt, setup()).await.is_ok());
    drop(h);
    drop(denied);
    let c = t.lock().unwrap();
    assert_eq!((c.attaches, c.begins, c.packs.len()), (2, 3, 3));
    assert_eq!((c.deletes, c.ends, c.detaches), (3, 2, 1));
}

struct Winner;
impl sdk::Plugin for Winner {
    const NAME: &'static str = "winner";
    const VERSION: &'static str = "1";
    const PACKS: &'static [sdk::PackInfo] = &[sdk::PackInfo::new("acme/left")];
    fn load(_: &str) -> Result<Self, sdk::Refusal> {
        Ok(Self)
    }
    fn new_pack(&self, _: &str, _: &str) -> Result<Box<dyn sdk::Pack>, sdk::Refusal> {
        Err(sdk::Refusal::new("linked winner"))
    }
}

#[tokio::test]
async fn linked_packs_cannot_read_host_defaults_after_an_empty_override() {
    let t = trace();
    let reads = Arc::new(AtomicUsize::new(0));
    let reader = Arc::clone(&reads);
    let mut defaults = HostResources::new();
    defaults
        .provide("tests/value", move || {
            reader.fetch_add(1, Ordering::Relaxed);
            Some(json!("host default"))
        })
        .unwrap();
    let h = Host::builder(FindTextPrompt::new("check.md", BOTH))
        .with_resources(defaults)
        .with_plugin(sdk::entry::<Fixture<false>>)
        .build();
    assert!(h.plugin_reports().iter().all(|r| r.failures().is_empty()));
    let before_run = reads.load(Ordering::Relaxed);
    assert_eq!(before_run, 2);
    let prompt = h.parse("check.md").unwrap();
    let result = execute(&h, &prompt, setup().resources(HostResources::new())).await;
    assert_eq!(reads.load(Ordering::Relaxed), before_run);
    assert_eq!(result.unwrap(), "1:1:{}");
    let c = t.lock().unwrap();
    assert_eq!((c.attaches, c.begins, c.packs.len()), (1, 1, 2));
}

#[tokio::test]
async fn registration_uses_the_winning_load_not_its_name() {
    let t = trace();
    let (set, reports) = PluginSet::builder()
        .with_plugin(sdk::entry::<Winner>)
        .with_plugin(sdk::entry::<Fixture<false>>)
        .build();
    let failure = &reports[1].failures()[0];
    assert_eq!(failure.code, ErrorCode::PluginLoadFailed);
    assert_eq!(failure.facts[&ErrorFact::Name], "acme/left");
    assert_eq!(failure.facts[&ErrorFact::Reason], "pack");
    assert!(!failure.facts.contains_key(&ErrorFact::Path));
    assert!(
        failure
            .message
            .ends_with(": Pack `acme/left` is already in the registry")
    );
    assert_eq!(reports[1].failures().len(), 1);
    assert!(set.packs().any(|info| info.fqn.as_ref() == "acme/right"));
    let h = host(&set);
    let prompt = h.parse("check.md").unwrap();
    let error = execute(&h, &prompt, setup()).await.unwrap_err();
    assert!(error.message.contains("linked winner"));
    assert_eq!(t.lock().unwrap().packs.len(), 1);

    let (linked, reports) = PluginSet::builder()
        .with_loaded_plugin(Arc::clone(&set.plugins()[1]))
        .with_loaded_plugin(Arc::clone(&set.plugins()[0]))
        .build();
    assert_eq!(reports[1].failures()[0].facts[&ErrorFact::Reason], "pack");
    assert!(execute(&host(&linked), &prompt, setup()).await.is_ok());
    assert_eq!(t.lock().unwrap().packs.len(), 3);

    t.lock().unwrap().refuse = "attach";
    let denied = host(&set);
    assert!(
        denied
            .parse("check.md")
            .unwrap_err()
            .message
            .contains("attachment denied")
    );
    let error = execute(&denied, &prompt, setup()).await.unwrap_err();
    assert!(error.message.contains("linked winner"));
    let plain = denied
        .parse_with(&*FindTextPrompt::new("plain.md", PLAIN), "plain.md")
        .unwrap();
    assert_eq!(execute(&denied, &plain, setup()).await.unwrap(), "ok");
    let c = t.lock().unwrap();
    assert_eq!((c.loads, c.begins, c.packs.len()), (1, 2, 3));
}
