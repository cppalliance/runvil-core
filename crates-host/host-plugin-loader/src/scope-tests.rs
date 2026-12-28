//! A linked two-Pack fixture records the pointers the loader passes back.

use std::cell::RefCell;
use std::num::NonZeroU32;
use std::ptr;
use std::sync::Arc;

use runvil_plugin::{Pack, PackRegistry, RenderContext};
use runvil_types::{ModelDescriptor, ModelId, PackId, ThinkingSupport};

use crate::fakes::*;
use crate::{HostResources, PluginReport, RunHandle, insert_plugin};

const SECOND: &str = "acme/second";

// Verb, attachment, execution and Pack instance, as received by the entry.
type Event = (RvVerb, usize, usize, usize);

#[derive(Default)]
struct Trace {
    events: Vec<Event>,
    hosts: usize,
    runs: usize,
    refuse: Option<RvVerb>,
    misuse: Option<RvVerb>,
    stateless: bool,
    omit_help: bool,
    bad_call: bool,
}

thread_local! {
    static TRACE: RefCell<Trace> = RefCell::default();
}

extern "C" fn entry(call: *mut RvCall) -> RvStatus {
    let verb = verb(call);
    TRACE.with_borrow_mut(|trace| {
        trace.bad_call |= !contract_holds(call, verb);
        // SAFETY: the loader lends this live call for the entry's duration.
        let (host, run) = unsafe { ((*call).plugin_host.addr(), (*call).plugin_run.addr()) };
        trace.events.push((verb, host, run, pack_run(call).addr()));
        if trace.refuse == Some(verb) {
            return refuse(call, "declined");
        }
        if trace.misuse == Some(verb) {
            refuse_as(call, ptr::null_mut(), rv_str("wrong context"));
            return RV_OK;
        }
        match verb {
            RV_PLUGIN_LOAD => {
                set_plugin(call, instance(PLUGIN_TAG));
                describe(call, "pair", "1.0");
                insert_pack(call, FAKE_PACK, "First");
                insert_pack(call, SECOND, "Second")
            }
            RV_HOST_ATTACH if !trace.stateless => {
                trace.hosts += 1;
                // SAFETY: the entry owns this output on attach.
                unsafe { (*call).plugin_host = instance(trace.hosts) };
                RV_OK
            }
            RV_RUN_BEGIN if !trace.stateless => {
                trace.runs += 1;
                // SAFETY: the entry owns this output on begin.
                unsafe { (*call).plugin_run = instance(100 + trace.runs) };
                RV_OK
            }
            RV_PACK_NEW => {
                if !trace.stateless {
                    let second = text(pack_args(call).pack) == SECOND;
                    set_pack_run(call, instance(PACK_TAG + usize::from(second)));
                }
                add_tool(call, "tool")
            }
            RV_PACK_HELP => {
                // SAFETY: RV_PACK_HELP lends the matching arguments and
                // callback for the duration of this query.
                let args = unsafe { &*(*call).args.cast::<RvPackHelpArgs>() };
                trace.bad_call |= text(args.pack) != FAKE_PACK;
                let help = if args.tool.len == 0 {
                    trace.bad_call |= !args.tool.ptr.is_null();
                    add_tool(call, "tool");
                    "Pack help"
                } else if text(args.tool) == "invalid" {
                    return add_tool(call, "tool");
                } else {
                    "Tool notes"
                };
                if trace.omit_help {
                    return RV_OK;
                }
                // SAFETY: this is the open query's context with static text.
                unsafe { (args.set_help)(args.ctx, rv_str(help)) }
            }
            RV_TOOL_CALL if text(step_args(call).arguments) == "null" => RV_PENDING,
            // SAFETY: `call` is a live `RvCall` for this step.
            RV_TOOL_CALL => finish(call, RV_RESULT_TRUSTED, &text(unsafe { (*call).resources })),
            RV_PACK_RENDER => {
                let mut tool = offered_tools(call).remove(0);
                tool.description = "Short".to_owned();
                add_tool_data(call, &tool)
            }
            _ => RV_OK,
        }
    })
}

fn events() -> Vec<Event> {
    TRACE.with_borrow_mut(|trace| {
        assert!(!trace.bad_call, "wrong ABI, arguments or context");
        std::mem::take(&mut trace.events)
    })
}

fn pair(run: &Arc<RunHandle>) -> [Arc<dyn Pack>; 2] {
    [
        run.new_pack(FAKE_PACK).expect("first Pack"),
        run.new_pack(SECOND).expect("second Pack"),
    ]
}

#[test]
fn scoped_queries_require_the_exact_offer_before_calling_the_plugin() {
    let plugin = loaded(entry);
    let host = plugin.attach().expect("Host");
    let run = host.begin_run(HostResources::new()).expect("run");
    events();
    for name in ["other/fake", "fake", "acme/unknown"] {
        assert!(run.new_pack(name).is_err());
        assert!(plugin.catalog(name).is_err());
        assert!(plugin.help(name, "").is_err());
    }
    assert!(events().is_empty());
    assert_eq!(
        pair(&run).map(|p| p.tools()[0].qualified_name().into_owned()),
        ["fake/tool", "second/tool"]
    );
}

#[test]
fn two_hosts_four_runs_eight_packs_keep_their_own_pointers_and_resources() {
    let plugin = loaded(entry);
    let report = PluginReport::new(vec![plugin.info()], Vec::new());
    assert_eq!(
        plugin
            .packs()
            .iter()
            .map(|p| p.fqn.as_ref())
            .collect::<Vec<_>>(),
        [FAKE_PACK, SECOND]
    );
    let a = plugin.attach().expect("first Host");
    let b = plugin.attach().expect("second Host");
    assert_eq!(
        events(),
        [
            (RV_PLUGIN_LOAD, 0, 0, 0),
            (RV_HOST_ATTACH, 0, 0, 0),
            (RV_HOST_ATTACH, 0, 0, 0),
        ]
    );
    drop(plugin);
    let mut packs = Vec::new();
    for (number, host) in [(1, &a), (2, &a), (3, &b), (4, &b)] {
        let mut resources = HostResources::new();
        resources
            .provide("acme/number", move || Some(json!(number)))
            .expect("valid resource");
        let run = host.begin_run(resources).expect("execution");
        packs.push(pair(&run));
        let host_id = if number <= 2 { 1 } else { 2 };
        assert_eq!(
            events(),
            [
                (RV_RUN_BEGIN, host_id, 0, 0),
                (RV_PACK_NEW, host_id, 100 + number, 0),
                (RV_PACK_NEW, host_id, 100 + number, 0),
            ]
        );
    }
    drop((a, b));
    for (index, [first, second]) in packs.into_iter().enumerate() {
        let number = index + 1;
        let host = if number <= 2 { 1 } else { 2 };
        let run = 100 + number;
        let output = call_tool(&*first, "tool", json!({})).expect("tool call");
        assert_eq!(output.text(), json!({"acme/number":number}).to_string());
        drop(first);
        drop(second);
        let mut expected = vec![
            (RV_TOOL_CALL, host, run, PACK_TAG),
            (RV_PACK_DELETE, host, run, PACK_TAG),
            (RV_PACK_DELETE, host, run, PACK_TAG + 1),
            (RV_RUN_END, host, run, 0),
        ];
        if number == 2 || number == 4 {
            expected.push((RV_HOST_DETACH, host, 0, 0));
        }
        if number == 4 {
            expected.push((RV_PLUGIN_UNLOAD, 0, 0, 0));
        }
        assert_eq!(events(), expected);
    }
    assert_eq!(report.plugins()[0].name(), "pair");
}

#[test]
fn stateless_scopes_end_even_when_the_pack_refuses() {
    TRACE.with_borrow_mut(|trace| {
        trace.stateless = true;
        trace.refuse = Some(RV_HOST_ATTACH);
    });
    let plugin = loaded(entry);
    assert_eq!(plugin.attach().expect_err("refusal").message, "declined");
    TRACE.with_borrow_mut(|trace| trace.refuse = Some(RV_RUN_BEGIN));
    let host = plugin.attach().expect("another Host");
    assert_eq!(
        host.begin_run(HostResources::new())
            .expect_err("refusal")
            .message,
        "declined"
    );
    TRACE.with_borrow_mut(|trace| trace.refuse = Some(RV_PACK_NEW));
    let run = host.begin_run(HostResources::new()).expect("another run");
    assert!(run.new_pack(FAKE_PACK).is_err());
    drop((plugin, host, run));
    let expected = [
        RV_PLUGIN_LOAD,
        RV_HOST_ATTACH,
        RV_HOST_ATTACH,
        RV_RUN_BEGIN,
        RV_RUN_BEGIN,
        RV_PACK_NEW,
        RV_RUN_END,
        RV_HOST_DETACH,
        RV_PLUGIN_UNLOAD,
    ];
    assert_eq!(events(), expected.map(|verb| (verb, 0, 0, 0)));
}

#[test]
fn a_bad_refusal_context_rejects_the_scope_even_if_the_entry_returns_ok() {
    let plugin = loaded(entry);
    TRACE.with_borrow_mut(|trace| trace.misuse = Some(RV_HOST_ATTACH));
    let error = plugin.attach().expect_err("wrong attach context");
    assert!(error.message.contains("RV_HOST_ATTACH"));
    TRACE.with_borrow_mut(|trace| trace.misuse = Some(RV_RUN_BEGIN));
    let host = plugin.attach().expect("valid attachment");
    let error = host
        .begin_run(HostResources::new())
        .expect_err("wrong begin context");
    assert!(error.message.contains("RV_RUN_BEGIN"));
    drop((host, plugin));
    assert_eq!(
        events(),
        [
            (RV_PLUGIN_LOAD, 0, 0, 0),
            (RV_HOST_ATTACH, 0, 0, 0),
            (RV_HOST_ATTACH, 0, 0, 0),
            (RV_RUN_BEGIN, 1, 0, 0),
            (RV_HOST_DETACH, 1, 0, 0),
            (RV_PLUGIN_UNLOAD, 0, 0, 0),
        ]
    );
}

#[test]
fn rendering_with_run_pointers_leaves_generic_help_unchanged() {
    let plugin = loaded(entry);
    let (generic, notes) = plugin.catalog(FAKE_PACK).expect("schemas");
    assert_eq!(notes.as_deref(), Some("Pack help"));
    let host = plugin.attach().expect("Host");
    let run = host.begin_run(HostResources::new()).expect("run");
    let pack = run.new_pack(FAKE_PACK).expect("Pack");
    let model = ModelDescriptor::new(
        ModelId::new("test", "small").expect("valid model id"),
        "Small model",
        NonZeroU32::new(4096).expect("positive context window"),
        ThinkingSupport::Never,
    );
    let rendered =
        block_on(pack.render(RenderContext::new("0.1", &model), pack.tools())).expect("render");
    assert_eq!(rendered[0].description, "Short");
    assert_eq!(generic[0].description, "A fake tool.");
    let (after, _) = plugin.catalog(FAKE_PACK).expect("schemas");
    assert_eq!(after[0].description, generic[0].description);
    assert_eq!(after[0].input_schema, rendered[0].input_schema);
    assert_eq!(
        events(),
        [
            (RV_PLUGIN_LOAD, 0, 0, 0),
            (RV_PACK_HELP, 0, 0, 0),
            (RV_HOST_ATTACH, 0, 0, 0),
            (RV_RUN_BEGIN, 1, 0, 0),
            (RV_PACK_NEW, 1, 101, 0),
            (RV_PACK_RENDER, 1, 101, PACK_TAG),
            (RV_PACK_HELP, 0, 0, 0),
        ]
    );
}

#[test]
fn pending_call_cancels_before_pack_run_host_and_plugin_teardown() {
    let plugin = loaded(entry);
    let host = plugin.attach().expect("Host");
    let run = host.begin_run(HostResources::new()).expect("run");
    let pack = run.new_pack(FAKE_PACK).expect("Pack");
    let call = test_call("tool");
    {
        let mut future = pack.call(call.context(), json!(null));
        assert!(
            future
                .as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                .is_pending()
        );
        drop((plugin, host, run));
        assert_eq!(events().last(), Some(&(RV_TOOL_CALL, 1, 101, PACK_TAG)));
    }
    drop(pack);
    assert_eq!(
        events(),
        [
            (RV_TOOL_CANCEL, 1, 101, PACK_TAG),
            (RV_PACK_DELETE, 1, 101, PACK_TAG),
            (RV_RUN_END, 1, 101, 0),
            (RV_HOST_DETACH, 1, 0, 0),
            (RV_PLUGIN_UNLOAD, 0, 0, 0),
        ]
    );
}

#[test]
fn standalone_factory_uses_the_offered_name_even_with_a_different_id() {
    let mut registry = PackRegistry::new();
    drop(insert_plugin(&mut registry, entry, &HostResources::new()));
    let (_, _, factory) = registry.into_entries().next().expect("a Pack");
    let factory = factory.expect("registered");
    let other = PackId::parse("second").expect("valid Pack id");
    let (schemas, _) = factory.catalog(&other).expect("schemas");
    let pack = factory.new_pack(&other).expect("Pack");
    assert_eq!(
        [
            schemas[0].qualified_name(),
            pack.tools()[0].qualified_name()
        ],
        ["fake/tool", "fake/tool"]
    );
}

#[test]
fn standalone_help_validates_schemas_before_any_execution() {
    TRACE.with_borrow_mut(|trace| trace.refuse = Some(RV_PACK_NEW));
    let mut registry = PackRegistry::new();
    drop(insert_plugin(&mut registry, entry, &HostResources::new()));
    let (_, id, factory) = registry.into_entries().next().expect("a Pack");
    let factory = factory.expect("registered");
    let (tools, notes) = factory.catalog(&id).expect("schemas");
    assert_eq!(notes.as_deref(), Some("Pack help"));
    assert_eq!(tools[0].qualified_name(), "fake/tool");
    assert_eq!(
        factory.tool_help(&id, "tool").expect("notes").as_deref(),
        Some("Tool notes")
    );
    let error = factory
        .tool_help(&id, "invalid")
        .expect_err("named query added a schema");
    assert!(error.message.contains("add_tool"));
    drop(factory);
    let expected = [
        RV_PLUGIN_LOAD,
        RV_PACK_HELP,
        RV_PACK_HELP,
        RV_PACK_HELP,
        RV_PLUGIN_UNLOAD,
    ];
    assert_eq!(events(), expected.map(|verb| (verb, 0, 0, 0)));
}

#[test]
fn omitted_notes_are_distinct_from_a_refusal() {
    let plugin = loaded(entry);
    TRACE.with_borrow_mut(|trace| trace.omit_help = true);
    let (tools, notes) = plugin.catalog(FAKE_PACK).unwrap();
    assert_eq!(tools[0].qualified_name(), "fake/tool");
    assert_eq!(notes, None);
    assert_eq!(plugin.help(FAKE_PACK, "tool").unwrap(), None);
    TRACE.with_borrow_mut(|trace| trace.refuse = Some(RV_PACK_HELP));
    assert_eq!(plugin.catalog(FAKE_PACK).unwrap_err().message, "declined");
    assert_eq!(
        plugin.help(FAKE_PACK, "tool").unwrap_err().message,
        "declined"
    );
}
