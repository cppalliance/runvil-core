//! Tests for the Host's Packs and each run's snapshot: `new` makes no
//! Pack, and each snapshot makes its own instance of each Pack the run
//! holds and of no other, a creation or readiness failure leaving that Pack
//! unavailable to that run alone and never waited on, and a run with no
//! user holding `runvil/user` unavailable; and the snapshot's roster,
//! catalog, preludes, and calls.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use futures_util::FutureExt as _;
use runvil_engine::cancel::CancelHandle;
use runvil_engine::effect::ToolCallRequest;
use runvil_engine::packs::RosterEntry;
use runvil_engine::vfs::{VfsError, VfsOp, VfsOutcome};
use runvil_engine::{Prompt, Run, RunParams, RunSeed, Step};
use runvil_plugin::{Pack, ToolContext, ToolFiles};
use runvil_plugin_sdk as sdk;
use runvil_types::{
    BoxFuture, Error, ErrorCode, ErrorFact, PackId, Timestamp, ToolCallOrigin, ToolCaller,
    ToolDescriptor, ToolId, ToolOutput,
};
use serde_json::{Value, json};

use super::{
    AttachedPlugins, Builtin, BuiltinPack, HostResources, Made, PackSet, PluginSet, RunPacks,
};

// Creation is synchronous on the test thread. Each load owns its own attempt count.
thread_local! {static BUILT: RefCell<Vec<String>> = const {RefCell::new(Vec::new())};}
struct Listed {
    id: String,
    tools: &'static [&'static str],
    ready: &'static str,
}
impl sdk::Pack for Listed {
    fn tools(&self) -> Vec<sdk::ToolInfo> {
        self.tools
            .iter()
            .map(|&name| {
                sdk::ToolInfo::new(
                    name,
                    "A listed tool.",
                    json!({"type":"object","properties":{}}),
                )
            })
            .collect()
    }
    fn prepare(
        &self,
        _: sdk::Preparation,
        _: &str,
    ) -> Option<BoxFuture<'static, Result<Value, sdk::Refusal>>> {
        match self.ready {
            "fails" => {
                let reason = format!("{} will not be ready", self.id);
                Some(Box::pin(async move { Err(sdk::Refusal::new(reason)) }))
            }
            "pends" => Some(Box::pin(std::future::pending())),
            _ => None,
        }
    }
    fn call<'a>(
        &'a self,
        cx: sdk::ToolCall<'a>,
    ) -> BoxFuture<'a, Result<sdk::ToolOutput, sdk::ToolError>> {
        Box::pin(async move {
            if cx.tool() == "probe" {
                let outcome = cx.read_range("/probe", 0, 1).await;
                return Ok(sdk::ToolOutput::trusted(format!("{outcome:?}")));
            }
            Ok(sdk::ToolOutput::trusted(format!(
                "{0}:{0}/{1}",
                self.id,
                cx.tool()
            )))
        })
    }
}

struct Offline;
impl sdk::Plugin for Offline {
    const NAME: &'static str = "offline";
    const VERSION: &'static str = "1";
    const PACKS: &'static [sdk::PackInfo] = &[sdk::PackInfo::new("acme/offline")];
    fn load(_: &str) -> Result<Self, sdk::Refusal> {
        Ok(Self)
    }
    fn attach_host(&self, _: &str) -> Result<Option<Box<dyn sdk::PluginHost>>, sdk::Refusal> {
        Err(sdk::Refusal::new("offline takes no configuration"))
    }
}

// Each invocation declares the exact static SDK catalog for one scenario.
macro_rules! listed_plugin {
    ($plugin:ident, $($fqn:literal $(=> $lua:literal)? : $tools:expr $(, ready = $ready:literal)?);+ $(;)?) => {
        struct $plugin(std::sync::atomic::AtomicUsize);
        impl sdk::Plugin for $plugin {
            const NAME: &'static str = "listed";
            const VERSION: &'static str = "1";
            const PACKS: &'static [sdk::PackInfo] = &[
                $(sdk::PackInfo::new($fqn)$(.lua_prelude($lua))?),+
            ];
            fn load(_: &str) -> Result<Self, sdk::Refusal> {
                Ok(Self(std::sync::atomic::AtomicUsize::new(0)))
            }
            fn new_pack(&self, pack: &str, _: &str) -> Result<Box<dyn sdk::Pack>, sdk::Refusal> {
                let attempt = self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                match pack {
                    $($fqn => listed(pack, $tools, concat!($($ready)?), attempt),)+
                    _ => Err(sdk::Refusal::new("unknown pack")),
                }
            }
        }
    };
}

fn listed(
    pack: &str,
    tools: &'static [&'static str],
    ready: &'static str,
    attempt: usize,
) -> Result<Box<dyn sdk::Pack>, sdk::Refusal> {
    let id = pack.split_once('/').unwrap().1.to_owned();
    BUILT.with_borrow_mut(|built| built.push(id.clone()));
    match id.as_str() {
        "broken" => Err(sdk::Refusal::new(
            "backed needs a backend, and it was handed none",
        )),
        "flaky" | "pending" if attempt == 0 => {
            Err(sdk::Refusal::new(format!("{id} is down for its first run")))
        }
        _ => Ok(Box::new(Listed { id, tools, ready })),
    }
}

#[path = "packs-tests-linked.rs"]
mod linked;
#[path = "packs-tests-pick.rs"]
mod pick;
#[path = "packs-tests-render.rs"]
mod render;

fn listed_tool(id: &str) -> ToolDescriptor {
    ToolId::parse(id).unwrap().into_tool_info(
        "A listed tool.",
        json!({ "type": "object", "properties": {} }),
    )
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
    fn from_set(set: &Arc<PluginSet>) -> Self {
        let packs = PackSet::from_set(set);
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

fn host<P: sdk::Plugin>() -> TestHost {
    TestHost::from_set(&PluginSet::builder().with_plugin(sdk::entry::<P>).build().0)
}

fn with_offline<P: sdk::Plugin>() -> TestHost {
    TestHost::from_set(
        &PluginSet::builder()
            .with_plugin(sdk::entry::<P>)
            .with_plugin(sdk::entry::<Offline>)
            .build()
            .0,
    )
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
    host.packs.make(prompt, has_user, &mut run, None)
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
    let empty_host = TestHost::from_set(&PluginSet::builder().build().0);
    assert_eq!(
        empty_host
            .list()
            .map(|info| info.fqn.as_ref())
            .collect::<Vec<_>>(),
        BuiltinPack::ALL.map(BuiltinPack::fqn)
    );
    for info in empty_host.list() {
        assert!(info.prelude.is_none(), "{} has a prelude", info.fqn);
        assert!(!info.description.is_empty(), "{}", info.fqn);
        assert!(Builtin.tools().is_empty());
    }
    listed_plugin!(Reserved,"runvil/subagents":&[];"runvil/user":&[];"acme/subagents":&[];"acme/user":&[]);
    let (set, reports) = PluginSet::builder()
        .with_plugin(sdk::entry::<Reserved>)
        .build();
    assert_eq!(reports[0].failures().len(), 4);
    for error in reports[0].failures() {
        assert_eq!(error.facts[&ErrorFact::Reason], "pack");
    }
    assert!(set.pack("user").is_none() && set.pack("subagents").is_none());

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
    listed_plugin!(Pair,"acme/kit":&["a"];"runvil/web":&["fetch"]);
    BUILT.take();
    let host = host::<Pair>();
    assert!(BUILT.take().is_empty());
    let plain = prompt("");
    let first = snapshot(&host, &plain).unwrap();
    assert_eq!(BUILT.with_borrow(Clone::clone), ["kit", "web"]);
    let second = snapshot(&host, &plain).unwrap();
    assert_eq!(BUILT.take(), ["kit", "web", "kit", "web"]);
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
    listed_plugin!(Pair,"runvil/kit":&["a"];"acme/poop":&["b"]);
    BUILT.take();
    let host = host::<Pair>();
    let run = snapshot(&host, &prompt("uses:\n  - acme/kit\n")).unwrap();
    assert_eq!(BUILT.take(), ["poop"]);
    assert_eq!(
        run.roster.get(&name("kit")),
        Some(&unavailable_for("acme/kit is not installed"))
    );
    assert_eq!(snapshot_ids(&run), ["poop/b"]);
}

#[test]
fn creation_refusal_is_local_to_one_run_and_skips_readiness() {
    listed_plugin!(Flaky,"acme/flaky":&["use"]);
    BUILT.take();
    let flaky_host = host::<Flaky>();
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
    assert_eq!(BUILT.take(), ["flaky", "flaky"]);
    listed_plugin!(Pending,"acme/pending":&[], ready = "pends");
    let p_host = host::<Pending>();
    let p_decl = prompt("uses:\n  - acme/pending\n");
    assert!(snapshot(&p_host, &p_decl).is_some());
    assert!(snapshot(&p_host, &p_decl).is_none());
}

#[test]
fn tools_and_readiness_panics_stay_local_to_the_pack() {
    struct Brittle(&'static str);
    impl Pack for Brittle {
        fn tools(&self) -> Vec<ToolDescriptor> {
            assert_ne!(self.0, "tools");
            Vec::new()
        }
        fn ready(&self) -> BoxFuture<'_, Result<(), Error>> {
            assert_ne!(self.0, "ready");
            Box::pin(async {
                assert_ne!(self.0, "poll");
                Ok(())
            })
        }
        fn call<'a>(
            &'a self,
            _: ToolContext<'a>,
            _: Value,
        ) -> BoxFuture<'a, Result<ToolOutput, Error>> {
            unreachable!()
        }
    }
    listed_plugin!(Pair,"acme/brittle":&[];"acme/good":&["echo"]);
    let h = host::<Pair>();
    let p = prompt("");
    for (mode, reason) in [
        ("tools", "the Pack panicked in tools"),
        ("ready", "the Pack panicked in ready"),
        ("poll", "the Pack panicked in ready"),
    ] {
        let (mut made, unresolved) = make(&h, &p, false);
        made.iter_mut()
            .find(|m| m.id.as_str() == "brittle")
            .unwrap()
            .pack = Ok(Arc::new(Brittle(mode)));
        assert!(
            super::wait_ready(&mut made, &CancelHandle::new())
                .now_or_never()
                .unwrap()
        );
        let run = RunPacks::snapshot(&p, made, unresolved, None);
        assert_eq!(
            run.roster.get(&name("brittle")),
            Some(&unavailable_for(reason))
        );
        assert_eq!(snapshot_ids(&run), ["good/echo"]);
    }
}

#[test]
fn tool_validation_and_prelude_ordering_follow_declared_packs() {
    let tools = ["kit/good", "other/escape", "kit/good"].map(listed_tool);
    assert_eq!(
        super::validated(
            &name("kit"),
            tools.to_vec(),
            &mut std::collections::BTreeSet::new()
        ),
        [listed_tool("kit/good")]
    );
    listed_plugin!(Preludes,"runvil/declared"=>"declared = {}":&["a"];"runvil/extra"=>"extra = {}":&["b"];"acme/other"=>"other = {}":&["c"]);
    let h = host::<Preludes>();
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
        Box::pin(async { Ok(VfsOutcome::Bytes(vec![1])) })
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
    let call = ToolCallRequest {
        tool: ToolId::parse(tool).unwrap(),
        alias: "alias".to_owned(),
        args: json!({}),
        origin: ToolCallOrigin::new("Only", ToolCaller::Script),
        model: None,
        survives_stop: false,
    };
    run.call(call, files, None).await
}

#[tokio::test]
async fn calls_route_by_pack_id_lend_caller_files_and_fail_for_unusable_packs() {
    listed_plugin!(Calls,"runvil/asks":&["probe"];"runvil/one":&["echo"];"runvil/two":&["echo"]);
    let h = host::<Calls>();
    let run = begin(&h, BTreeMap::new(), &prompt(""));
    let files = Arc::new(NotedFiles::default());

    let output = call_with(&run, "asks/probe", Arc::clone(&files) as _)
        .await
        .expect("the call answers");
    assert_eq!(output.text(), "Ok([1])");
    assert_eq!(
        *files.asked.lock().unwrap(),
        [VfsOp::ReadRange {
            offset: 0,
            len: 1,
            path: "/probe".to_owned()
        }]
    );

    assert_eq!(call(&run, "one/echo").await.unwrap().text(), "one:one/echo");
    assert_eq!(call(&run, "two/echo").await.unwrap().text(), "two:two/echo");

    let missing_err = call(&run, "three/echo").await.expect_err("no Pack three");
    assert_eq!(missing_err.code, ErrorCode::Internal);
    assert!(missing_err.to_string().contains("three/echo"));
}
