//! Tests for the Host's Packs and each run's snapshot: `new` makes no
//! Pack, and each snapshot makes its own instance of each Pack the run
//! holds and of no other, a factory's refusal or panic leaving that Pack
//! unavailable to that run alone and never waited on, and a run with no
//! user holding `runvil/user` unavailable; and the snapshot's roster,
//! catalog, preludes, and calls.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::FutureExt as _;
use runvil_engine::cancel::CancelHandle;
use runvil_engine::packs::RosterEntry;
use runvil_engine::vfs::{VfsError, VfsOp, VfsOutcome};
use runvil_engine::{Prompt, Run, RunParams, RunSeed, Step};
use runvil_plugin::{Pack, PackInfo, PackRegistry, ToolContext, ToolFiles};
use runvil_types::{
    BoxFuture, Error, ErrorCode, ErrorFact, PackId, Timestamp, ToolCallOrigin, ToolCaller,
    ToolDescriptor, ToolId, ToolOutput,
};
use serde_json::{Value, json};

use super::{
    AttachedPlugins, Builtin, BuiltinPack, HostResources, Made, PackSet, PluginSet, RunPacks,
};

#[path = "packs-tests-linked.rs"]
mod linked;
#[path = "packs-tests-pick.rs"]
mod pick;
#[path = "packs-tests-render.rs"]
mod render;

/// Configurable test Pack supporting tool lists, ready behavior (`"fails"`,
/// `"pends"`, `"panic"`, `"panic-polled"`), `tools` panic (`"panic-tools"`),
/// and file-probing calls (`"probe"`).
struct Listed {
    name: PackId,
    tools: Vec<ToolDescriptor>,
    mode: Option<String>,
}

impl Pack for Listed {
    fn tools(&self) -> Vec<ToolDescriptor> {
        assert_ne!(
            self.mode.as_deref(),
            Some("panic-tools"),
            "the tools method breaks"
        );
        self.tools.clone()
    }

    fn ready(&self) -> BoxFuture<'_, Result<(), Error>> {
        match self.mode.as_deref() {
            Some("fails") => {
                let reason = format!("{} will not be ready", self.name);
                Box::pin(async move { Err(Error::from_text(ErrorCode::ToolOther, reason)) })
            }
            Some("pends") => Box::pin(std::future::pending()),
            Some("panic-polled") => Box::pin(async { panic!("the ready future breaks") }),
            Some("panic") => panic!("the ready method breaks"),
            _ => Box::pin(async { Ok(()) }),
        }
    }

    fn call<'a>(
        &'a self,
        cx: ToolContext<'a>,
        _args: Value,
    ) -> BoxFuture<'a, Result<ToolOutput, Error>> {
        let probe = self.mode.as_deref() == Some("probe");
        Box::pin(async move {
            if probe {
                let op = VfsOp::Exists {
                    path: "/probe".to_owned(),
                };
                let outcome = cx.files().request(op).await;
                return Ok(ToolOutput::trusted(format!("{outcome:?}")));
            }
            Ok(ToolOutput::trusted(format!("{}:{}", self.name, cx.tool())))
        })
    }
}

type Factory = Box<dyn Fn(&PackId) -> Result<Arc<dyn Pack>, Error> + Send + Sync>;

fn new_listed(name: &PackId, config: &Value) -> Arc<dyn Pack> {
    let tools = config["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| listed_tool(entry["id"].as_str().unwrap()))
        .collect();
    Arc::new(Listed {
        name: name.clone(),
        tools,
        mode: config["ready"].as_str().map(str::to_owned),
    })
}

fn listed(config: Value) -> Factory {
    Box::new(move |name: &PackId| -> Result<Arc<dyn Pack>, Error> { Ok(new_listed(name, &config)) })
}

fn recorded(config: Value, built: Arc<Mutex<Vec<String>>>) -> Factory {
    Box::new(move |name: &PackId| -> Result<Arc<dyn Pack>, Error> {
        built.lock().unwrap().push(name.to_string());
        Ok(new_listed(name, &config))
    })
}

fn listed_tool(id: &str) -> ToolDescriptor {
    ToolId::parse(id).unwrap().into_tool_info(
        "A listed tool.",
        json!({ "type": "object", "properties": {} }),
    )
}

fn backed(backend: Option<&'static str>) -> Factory {
    Box::new(move |name: &PackId| -> Result<Arc<dyn Pack>, Error> {
        if backend.is_none() {
            return Err(Error::from_text(
                ErrorCode::ToolOther,
                "backed needs a backend, and it was handed none",
            ));
        }
        Ok(new_listed(
            name,
            &json!({ "tools": [tool(&format!("{name}/use"))] }),
        ))
    })
}

const fn info(fqn: &'static str) -> PackInfo {
    PackInfo::new(fqn)
}

fn tool(id: &str) -> Value {
    json!({ "id": id })
}

fn offering(ids: &[&str]) -> Value {
    let tools: Vec<Value> = ids.iter().map(|id| tool(id)).collect();
    json!({ "tools": tools })
}

fn name(text: &str) -> PackId {
    PackId::parse(text).unwrap()
}

struct TestHost {
    packs: PackSet,
    attached: AttachedPlugins,
}

impl fmt::Debug for TestHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.packs.fmt(f)
    }
}

impl TestHost {
    fn from_registry(registry: PackRegistry) -> Self {
        let (set, _) = PluginSet::builder()
            .with_rust_plugin(move |r| {
                *r = registry;
                Ok(())
            })
            .build();
        let packs = PackSet::from_set(&set);
        let attached = set.attach();
        Self { packs, attached }
    }

    fn list(&self) -> impl Iterator<Item = &runvil_plugin::PackDescriptor> {
        self.packs.list()
    }

    fn check_declared(&self, prompt: &Prompt) -> Result<(), Error> {
        self.packs.check_declared(prompt, &self.attached)
    }
}

fn host(packs: &[(PackInfo, Value)]) -> TestHost {
    host_with(
        packs
            .iter()
            .map(|(info, config)| (*info, listed(config.clone())))
            .collect(),
    )
}

fn host_with(packs: Vec<(PackInfo, Factory)>) -> TestHost {
    let mut registry = PackRegistry::new();
    for (info, factory) in packs {
        registry.insert(info, factory).unwrap();
    }
    TestHost::from_registry(registry)
}

fn source(frontmatter: &str) -> String {
    format!(
        "---\nname: host-test\ndescription: d\nrunvil: 0\n{frontmatter}---\n\n\
         ## Only\n\nDone.\n"
    )
}

fn prompt(frontmatter: &str) -> Prompt {
    let source = source(frontmatter);
    Prompt::parse(&|_: &str| Ok(source.clone()), "prompt").unwrap()
}

fn linking(own: &str, linked: &[(&str, &str)]) -> Prompt {
    let names: Vec<&str> = linked.iter().map(|(name, _)| *name).collect();
    let main = source(&format!("{own}prompts: [{}]\n", names.join(", ")));
    let sources: BTreeMap<String, String> = linked
        .iter()
        .map(|(name, frontmatter)| ((*name).to_owned(), source(frontmatter)))
        .collect();
    let finder = move |name: &str| -> Result<String, Error> {
        Ok(sources.get(name).unwrap_or(&main).clone())
    };
    Prompt::parse(&finder, "prompt").unwrap()
}

fn make<'a>(
    host: &'a TestHost,
    prompt: &Prompt,
    has_user: bool,
) -> (Vec<Made<'a>>, BTreeMap<PackId, Option<String>>) {
    let mut run = host.attached.begin_run(HostResources::new());
    host.packs
        .make(prompt, has_user, host.attached.plugin_set(), &mut run, None)
}

fn begin(host: &TestHost, mut failures: BTreeMap<&str, String>, prompt: &Prompt) -> RunPacks {
    let (mut made, unresolved) = make(host, prompt, false);
    for item in &mut made {
        if let Some(reason) = failures.remove(item.info.fqn.as_ref()) {
            item.pack = Err(reason);
        }
    }
    RunPacks::snapshot(prompt, made, unresolved, None)
}

fn snapshot(host: &TestHost, prompt: &Prompt) -> Option<RunPacks> {
    host.packs
        .snapshot(
            prompt,
            false,
            &CancelHandle::new(),
            &host.attached,
            &HostResources::new(),
            None,
        )
        .now_or_never()
        .flatten()
}

fn snapshot_ids(run: &RunPacks) -> Vec<String> {
    run.catalog
        .tools()
        .iter()
        .map(|(id, _)| id.to_string())
        .collect()
}

fn catalog_ids(host: &TestHost, prompt: &Prompt) -> Vec<String> {
    snapshot_ids(&begin(host, BTreeMap::new(), prompt))
}

fn usable(host: &TestHost, prompt: &Prompt) -> Vec<String> {
    let run = begin(host, BTreeMap::new(), prompt);
    run.roster
        .into_iter()
        .filter(|(_, entry)| matches!(entry, RosterEntry::Usable { .. }))
        .map(|(name, _)| name.to_string())
        .collect()
}

fn usable_from(vendor: &str) -> RosterEntry {
    RosterEntry::Usable {
        vendor: vendor.to_owned(),
    }
}

fn unavailable_for(reason: &str) -> RosterEntry {
    RosterEntry::Unavailable {
        reason: reason.to_owned(),
    }
}

fn refusal(run: &RunPacks, prompt: &Prompt) -> String {
    let ctx = RunParams::new(RunSeed::from_bytes([0; 32]), Timestamp::UNIX_EPOCH)
        .with_packs(run.roster.clone());
    match Run::new(Arc::new(prompt.clone()), "{}", ctx).step() {
        Step::Done {
            result: Err(error), ..
        } => error.located_message(),
        other => panic!("the run's first step refuses it: {other:?}"),
    }
}

#[test]
fn builtins_have_valid_descriptions_no_tools_or_prelude_and_reserve_their_pack_ids() {
    let empty_host = host(&[]);
    assert_eq!(
        empty_host
            .list()
            .map(|info| info.fqn.as_ref())
            .collect::<Vec<_>>(),
        BuiltinPack::ALL.map(BuiltinPack::fqn)
    );
    for info in empty_host.list() {
        let (_, id_str) = info.fqn.split_once('/').unwrap();
        assert!(info.prelude.is_none(), "{} has a prelude", info.fqn);
        assert!(!info.description.is_empty(), "{}", info.fqn);
        assert!(Builtin.tools().is_empty());

        for fqn in [info.fqn.clone(), format!("acme/{id_str}").into()] {
            let mut offered = info.clone();
            offered.fqn = fqn;
            let err = PackRegistry::new()
                .insert(offered, |_: &PackId| -> Result<Arc<dyn Pack>, Error> {
                    Ok(Arc::new(Builtin))
                })
                .expect_err("the registry refuses a built-in's name and its Pack id");
            assert_eq!(
                err.facts.get(&ErrorFact::Reason),
                Some(&json!("pack_id_taken"))
            );
        }
    }

    assert_eq!(usable(&empty_host, &prompt("")), ["subagents"]);
    assert!(catalog_ids(&empty_host, &prompt("")).is_empty());
    let declares = prompt("uses:\n  - subagents\n");
    let run = begin(&empty_host, BTreeMap::new(), &declares);
    assert_eq!(
        run.roster.get(&name("subagents")),
        Some(&usable_from("runvil"))
    );
    assert!(run.catalog.tools().is_empty() && run.preludes.is_empty());
}

#[test]
fn snapshot_roster_instance_isolation_and_user_pack_gate_hold() {
    let built = Arc::new(Mutex::new(Vec::new()));
    let host = host_with(vec![
        (
            info("acme/kit"),
            recorded(offering(&["kit/a"]), Arc::clone(&built)),
        ),
        (
            info("runvil/web"),
            recorded(offering(&["web/fetch"]), Arc::clone(&built)),
        ),
    ]);
    assert!(built.lock().unwrap().is_empty());
    let plain = prompt("");
    let first = snapshot(&host, &plain).unwrap();
    assert_eq!(*built.lock().unwrap(), ["kit", "web"]);
    let second = snapshot(&host, &plain).unwrap();
    assert_eq!(*built.lock().unwrap(), ["kit", "web", "kit", "web"]);
    for id in ["kit", "web"] {
        assert!(!Arc::ptr_eq(
            first.usable.get(&name(id)).unwrap(),
            second.usable.get(&name(id)).unwrap()
        ));
    }
    assert_eq!(snapshot_ids(&first), ["kit/a", "web/fetch"]);
    let shown = format!("{host:?}");
    for fqn in ["acme/kit", "runvil/subagents", "runvil/user", "runvil/web"] {
        assert!(shown.contains(fqn), "{shown}");
    }

    // Only a run with `has_user = true` holds `runvil/user` usable.
    for p in [prompt(""), prompt("uses:\n  - user\n")] {
        let (made_t, unres_t) = make(&host, &p, true);
        let run_t = RunPacks::snapshot(&p, made_t, unres_t, None);
        assert_eq!(
            run_t.roster.get(&name("user")),
            Some(&usable_from("runvil"))
        );
        let (made_f, unres_f) = make(&host, &p, false);
        let run_f = RunPacks::snapshot(&p, made_f, unres_f, None);
        assert_eq!(
            run_f.roster.get(&name("user")),
            Some(&unavailable_for("this run has no user"))
        );
    }
}

#[test]
fn a_pack_whose_id_an_unresolved_entry_names_is_never_made() {
    let built = Arc::new(Mutex::new(Vec::new()));
    let host = host_with(vec![
        (
            info("runvil/kit"),
            recorded(offering(&["kit/a"]), Arc::clone(&built)),
        ),
        (
            info("acme/poop"),
            recorded(offering(&["poop/b"]), Arc::clone(&built)),
        ),
    ]);
    let run = snapshot(&host, &prompt("uses:\n  - acme/kit\n")).unwrap();
    assert_eq!(*built.lock().unwrap(), ["poop"]);
    assert_eq!(
        run.roster.get(&name("kit")),
        Some(&unavailable_for("acme/kit is not installed"))
    );
    assert_eq!(snapshot_ids(&run), ["poop/b"]);
}

#[test]
fn factory_refusals_and_panics_in_factory_tools_or_ready_contain_per_run_without_unwinding() {
    // 1. Flaky factory refuses run 1 (skipping ready), then succeeds on run 2
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    let mut registry = PackRegistry::new();
    registry
        .insert(
            info("acme/flaky"),
            move |id: &PackId| -> Result<Arc<dyn Pack>, Error> {
                if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Err(Error::from_text(
                        ErrorCode::ToolOther,
                        "flaky is down for its first run",
                    ));
                }
                Ok(Arc::new(Listed {
                    name: id.clone(),
                    tools: vec![listed_tool("flaky/use")],
                    mode: None,
                }))
            },
        )
        .unwrap();
    let flaky_host = TestHost::from_registry(registry);
    let declares = prompt("uses:\n  - acme/flaky\n");
    assert!(flaky_host.check_declared(&declares).is_ok());
    let first = snapshot(&flaky_host, &declares).unwrap();
    assert_eq!(
        first.roster.get(&name("flaky")),
        Some(&unavailable_for("flaky is down for its first run"))
    );
    assert_eq!(
        refusal(&first, &declares),
        "the environment cannot satisfy this prompt:\n\
         - flaky is unavailable: flaky is down for its first run (at prompt:5)"
    );
    let second = snapshot(&flaky_host, &declares).unwrap();
    assert_eq!(
        second.roster.get(&name("flaky")),
        Some(&usable_from("acme"))
    );
    assert_eq!(snapshot_ids(&second), ["flaky/use"]);
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // 2. Refused factory never has its `ready` polled
    let p_calls = AtomicUsize::new(0);
    let mut reg2 = PackRegistry::new();
    reg2.insert(
        info("acme/pending"),
        move |id: &PackId| -> Result<Arc<dyn Pack>, Error> {
            if p_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(Error::from_text(ErrorCode::ToolOther, "down"));
            }
            Ok(Arc::new(Listed {
                name: id.clone(),
                tools: Vec::new(),
                mode: Some("pends".to_owned()),
            }))
        },
    )
    .unwrap();
    let p_host = TestHost::from_registry(reg2);
    let p_decl = prompt("uses:\n  - acme/pending\n");
    assert!(snapshot(&p_host, &p_decl).is_some());
    assert!(snapshot(&p_host, &p_decl).is_none());

    // 3. Panics in factory, `tools()`, `ready()`, and `ready()` future are caught and isolated
    for (mode, expected_reason) in [
        ("panic-factory", "the Pack's factory panicked"),
        ("panic-tools", "the Pack panicked in tools"),
        ("panic", "the Pack panicked in ready"),
        ("panic-polled", "the Pack panicked in ready"),
    ] {
        let mut reg = PackRegistry::new();
        reg.insert(
            info("acme/brittle"),
            move |id: &PackId| -> Result<Arc<dyn Pack>, Error> {
                assert_ne!(mode, "panic-factory", "the brittle factory breaks");
                Ok(Arc::new(Listed {
                    name: id.clone(),
                    tools: Vec::new(),
                    mode: Some(mode.to_owned()),
                }))
            },
        )
        .unwrap();
        let h = TestHost::from_registry(reg);
        let decl = prompt("uses:\n  - acme/brittle\n");
        let run = snapshot(&h, &decl).expect("snapshot catches panic");
        assert_eq!(
            run.roster.get(&name("brittle")),
            Some(&unavailable_for(expected_reason)),
            "{mode}"
        );
    }
}

#[test]
fn tool_validation_and_prelude_ordering_follow_declared_packs() {
    let h = host(&[(
        info("runvil/kit"),
        offering(&["kit/good", "other/escape", "kit/good"]),
    )]);
    assert_eq!(catalog_ids(&h, &prompt("")), ["kit/good"]);

    let declared = info("runvil/declared").prelude("declared = {}\n");
    let extra = info("runvil/extra").prelude("extra = {}\n");
    let other = info("acme/other").prelude("other = {}\n");
    let h = host(&[
        (declared, offering(&["declared/a"])),
        (extra, offering(&["extra/b"])),
        (other, offering(&["other/c"])),
    ]);
    let p = prompt("uses:\n  - acme/other\n  - declared\n");
    assert_eq!(catalog_ids(&h, &p), ["declared/a", "extra/b", "other/c"]);
    let run = begin(&h, BTreeMap::new(), &p);
    let preludes: Vec<String> = run
        .preludes
        .iter()
        .map(|prelude| prelude.pack().to_string())
        .collect();
    assert_eq!(preludes, ["other", "declared"]);
}

struct NoFiles;

impl ToolFiles for NoFiles {
    fn request(&self, op: VfsOp) -> BoxFuture<'_, Result<VfsOutcome, VfsError>> {
        unreachable!("no tool of this call asks for a file operation: {op:?}")
    }
}

#[derive(Default)]
struct NotedFiles {
    asked: Mutex<Vec<VfsOp>>,
}

impl ToolFiles for NotedFiles {
    fn request(&self, op: VfsOp) -> BoxFuture<'_, Result<VfsOutcome, VfsError>> {
        self.asked.lock().unwrap().push(op);
        Box::pin(async { Ok(VfsOutcome::Bool(true)) })
    }
}

async fn call(run: &RunPacks, tool: &str) -> Result<ToolOutput, Error> {
    call_with(run, tool, Arc::new(NoFiles)).await
}

async fn call_with(
    run: &RunPacks,
    tool: &str,
    files: Arc<dyn ToolFiles>,
) -> Result<ToolOutput, Error> {
    let origin = ToolCallOrigin::new("Only", ToolCaller::Script);
    let tool = ToolId::parse(tool).unwrap();
    run.call(
        tool,
        "alias".to_owned(),
        origin,
        None,
        json!({}),
        files,
        None,
    )
    .await
}

#[tokio::test]
async fn calls_route_by_pack_id_lend_caller_files_and_fail_for_unusable_packs() {
    let h = host(&[
        (
            info("runvil/asks"),
            json!({ "tools": [tool("asks/probe")], "ready": "probe" }),
        ),
        (info("runvil/one"), offering(&["one/echo"])),
        (info("runvil/two"), offering(&["two/echo"])),
    ]);
    let run = begin(&h, BTreeMap::new(), &prompt(""));
    let files = Arc::new(NotedFiles::default());

    let output = call_with(&run, "asks/probe", Arc::clone(&files) as _)
        .await
        .expect("the call answers");
    assert_eq!(output.text(), "Ok(Bool(true))");
    assert_eq!(
        *files.asked.lock().unwrap(),
        [VfsOp::Exists {
            path: "/probe".to_owned()
        }]
    );

    assert_eq!(call(&run, "one/echo").await.unwrap().text(), "one:one/echo");
    assert_eq!(call(&run, "two/echo").await.unwrap().text(), "two:two/echo");

    let missing_err = call(&run, "three/echo").await.expect_err("no Pack three");
    assert_eq!(missing_err.code, ErrorCode::Internal);
    assert!(missing_err.to_string().contains("three/echo"));
}
