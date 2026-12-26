//! Tests for the Packs a Plugin's entry point inserts: what reaches the
//! registry, what one run's instance holds, what `add_tool` and the Pack
//! `refuse` accept, and that RV_PACK_DELETE and RV_PLUGIN_UNLOAD each
//! come once, in that order.

use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use runvil_plugin::PackRegistry;
use runvil_types::{ErrorCode, ErrorFact, ToolDescriptor};
use serde_json::json;

use crate::fakes::*;
use crate::plugin::{HostResources, insert_plugin};

#[path = "pack-tests-render.rs"]
mod render;

pack_fake!(
    good,
    {
        pub(super) static WELL_FORMED: AtomicUsize = AtomicUsize::new(0);
        pub(super) static PACK_NAME: Mutex<String> = Mutex::new(String::new());
    },
    new: |call| {
        WELL_FORMED.store(usize::from(contract_holds(call, RV_PACK_NEW)), Ordering::SeqCst);
        if let Ok(mut name) = PACK_NAME.lock() {
            *name = text(pack_args(call).pack);
        }
        set_pack_run(call, instance(PACK_TAG));
        add_tool_data(
            call,
            &runvil_types::ToolDescriptor::new(
                "fetch",
                "Fetches a page.",
                json!({ "type": "object", "properties": { "url": { "type": "string" } } }),
            )
            .with_wire_name("Fetch"),
        );
        add_tool(call, "search")
    },
    step: |_call| RV_ERR_UNSUPPORTED
);

#[test]
fn a_plugins_pack_goes_into_the_registry_and_makes_instances_with_tools_and_flags() {
    let mut packs = PackRegistry::new();
    let plugin =
        insert_into(&mut packs, good::entry, &HostResources::new()).expect("the Plugin loads");
    assert_eq!(plugin.name(), "fake");
    let listed: Vec<(&str, &str)> = packs
        .list()
        .map(|info| (info.fqn.as_ref(), info.description.as_ref()))
        .collect();
    assert_eq!(listed, [(FAKE_PACK, "A fake Pack")]);

    let pack = made(good::entry);
    assert_eq!(good::WELL_FORMED.load(Ordering::SeqCst), 1);
    assert_eq!(*good::PACK_NAME.lock().expect("the lock holds"), FAKE_PACK);
    let tools = pack.tools();
    let listed: Vec<(String, Option<&str>, &str)> = tools
        .iter()
        .map(|tool| {
            (
                tool.qualified_name().into_owned(),
                tool.wire_name.as_deref(),
                tool.description.as_str(),
            )
        })
        .collect();
    assert_eq!(
        listed,
        [
            ("fake/fetch".to_owned(), Some("Fetch"), "Fetches a page."),
            ("fake/search".to_owned(), None, "A fake tool."),
        ]
    );
    assert_eq!(
        tools[0].input_schema,
        json!({ "type": "object", "properties": { "url": { "type": "string" } } })
    );
    assert!(tools.iter().all(|tool| !tool.structured_output
        && !tool.observe_replay
        && !tool.survives_stop
        && !tool.describes_tools
        && !tool.model_only_call
        && !tool.changes_files));

    // Tool with `changes_files: true` sets `changes_files` and preserves hints and metadata.
    let pack = made(script_pack_new(|call| {
        set_pack_run(call, instance(PACK_TAG));
        add_tool(call, "read");
        add_tool_data(
            call,
            &ToolDescriptor::new(
                "write",
                "A fake tool.",
                json!({ "type": "object", "properties": {} }),
            )
            .with_title("Write File")
            .with_observe_replay(true)
            .with_read_only_hint(Some(false))
            .with_changes_files(true),
        )
    }));
    let tools = pack.tools();
    let flagged: Vec<(String, bool)> = tools
        .iter()
        .map(|tool| (tool.qualified_name().into_owned(), tool.changes_files))
        .collect();
    assert_eq!(
        flagged,
        [
            ("fake/read".to_owned(), false),
            ("fake/write".to_owned(), true)
        ]
    );
    assert_eq!(tools[1].title(), Some("Write File"));
    assert!(tools[1].observe_replay());
    assert_eq!(tools[1].read_only_hint(), Some(false));

    // Instance with no tools is made.
    let empty_pack = made(script_pack_new(|call| {
        set_pack_run(call, instance(PACK_TAG));
        RV_OK
    }));
    assert!(empty_pack.tools().is_empty());
}

/// A linked Pack whose observer accepts a saved answer only with its
/// original arguments and trust. No live invocation can satisfy the test.
extern "C" fn replay_fixture(call: *mut RvCall) -> RvStatus {
    if verb(call) != RV_PACK_OBSERVE_REPLAY {
        return scripted_entry(call);
    }
    if !contract_holds(call, RV_PACK_OBSERVE_REPLAY) || pack_run(call) != instance(PACK_TAG) {
        return RV_ERR_MISUSE;
    }
    // SAFETY: the Host lends this verb's arguments for the entire call,
    // and each non-null result remains live until this callback returns.
    let args = unsafe { &*(*call).args.cast::<RvPackObserveReplayArgs>() };
    if args.caller != RV_CALLER_SCRIPT
        || text(args.section) != "Collect"
        || text(args.entry) != "0.1"
        || !text(args.model).is_empty()
        || text(args.tool) != "add"
        || text(args.arguments) != r#"{"text":"α"}"#
    {
        return RV_ERR_MISUSE;
    }
    // SAFETY: the optional result is borrowed from the same live record.
    let Some(saved) = (unsafe { args.result.as_ref() }) else {
        return RV_OK;
    };
    if saved.size != size_u32::<RvToolResult>() {
        return RV_ERR_MISUSE;
    }
    match saved.kind {
        RV_RESULT_UNTRUSTED if text(saved.text) == "body" => RV_OK,
        RV_RESULT_BACKEND if text(saved.text) == "offline" => RV_OK,
        _ => refuse(call, "incorrect receipt"),
    }
}

#[test]
fn a_linked_pack_observes_recorded_success_error_and_drop_and_can_refuse() {
    use runvil_plugin::{ReplayCall, ToolCallOrigin};
    use runvil_types::{Error, ToolCaller, ToolId, ToolOutput};

    script_pack_new(|call| {
        set_pack_run(call, instance(PACK_TAG));
        add_tool_data(
            call,
            &ToolDescriptor::new("add", "Add.", json!({"type":"object"})).with_observe_replay(true),
        )
    });
    let pack = made(replay_fixture);
    let call = ReplayCall {
        tool: &ToolId::parse("fake/add").unwrap(),
        args: &json!({"text":"α"}),
        origin: &ToolCallOrigin::new("Collect", ToolCaller::Script).with_entry("0.1"),
        model: None,
        result: None,
    };
    pack.observe_replay(call).unwrap();
    for result in [
        Ok(ToolOutput::untrusted("body")),
        Err(Error::from_text(ErrorCode::ToolBackend, "offline")),
    ] {
        pack.observe_replay(ReplayCall {
            result: Some(&result),
            ..call
        })
        .unwrap();
    }
    let bad = Ok(ToolOutput::trusted("body"));
    let error = pack
        .observe_replay(ReplayCall {
            result: Some(&bad),
            ..call
        })
        .unwrap_err();
    assert_eq!(error.prose, "incorrect receipt");
    let missing = made(script_pack_new(|call| {
        set_pack_run(call, instance(PACK_TAG));
        add_tool_data(
            call,
            &ToolDescriptor::new("add", "Add.", json!({"type":"object"})).with_observe_replay(true),
        )
    }));
    let error = missing.observe_replay(call).unwrap_err();
    assert!(error.prose.contains("RV_PACK_OBSERVE_REPLAY"));
}

pack_fake!(
    kept,
    {
        pub(super) static PACK_CTX: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
    },
    new: |call| {
        PACK_CTX.store(ctx(call), Ordering::SeqCst);
        set_pack_run(call, instance(PACK_TAG));
        add_tool(call, "fetch")
    },
    step: |_call| RV_ERR_UNSUPPORTED
);

#[test]
fn pack_instances_keep_plugin_loaded_delete_once_with_pointer_and_unload_last() {
    let mut packs = PackRegistry::new();
    drop(insert_into(&mut packs, kept::entry, &HostResources::new()).expect("the Plugin loads"));
    assert_eq!(kept::UNLOADS.load(Ordering::SeqCst), 0);
    let (_info, id, factory) = packs
        .into_entries()
        .find(|(info, _, _)| info.fqn.as_ref() == FAKE_PACK)
        .expect("the Plugin inserted its Pack");
    let factory = factory.expect("the Pack is usable");
    let first = factory.new_pack(&id).expect("the first run's instance");
    let second = factory.new_pack(&id).expect("the second run's instance");
    assert!(!Arc::ptr_eq(&first, &second));
    drop(factory);
    drop(first);
    assert_eq!(kept::DELETES.load(Ordering::SeqCst), 1);
    assert_eq!(kept::DELETED.load(Ordering::SeqCst), instance(PACK_TAG));
    assert_eq!(kept::UNLOADS.load(Ordering::SeqCst), 0);

    // Calling callbacks through a stashed `RV_PACK_NEW` ctx after `RV_PACK_DELETE` answers misuse.
    let stashed = kept::PACK_CTX.load(Ordering::SeqCst);
    let late_json = default_tool_json("late");
    let tool = tool_info_json(&late_json);
    let done = result(RV_RESULT_TRUSTED, rv_str("done"));
    // SAFETY: callbacks validate the open session before reading `stashed`.
    unsafe {
        assert_eq!(
            crate::pack::add_tool::<RV_PACK_NEW>(stashed, &raw const tool),
            RV_ERR_MISUSE
        );
        assert_eq!(describe_with(stashed, "acme-url", "1.0.0"), RV_ERR_MISUSE);
        assert_eq!(crate::call::finish(stashed, &raw const done), RV_ERR_MISUSE);
    }

    drop(second);
    assert_eq!(kept::DELETES.load(Ordering::SeqCst), 2);
    assert_eq!(kept::UNLOADS.load(Ordering::SeqCst), 1);
    assert_eq!(
        *kept::ORDER.lock().expect("the lock holds"),
        [RV_PACK_DELETE, RV_PACK_DELETE, RV_PLUGIN_UNLOAD]
    );
}

#[test]
fn a_pack_the_registry_refuses_is_a_failure_and_its_plugin_stays_in_the_report() {
    let mut packs = PackRegistry::new();
    let resources = HostResources::new();
    // Reserve the name without touching the lifetime test's unload counter.
    let first = script_pack_new(|_| RV_ERR_UNSUPPORTED);
    let _first = insert_into(&mut packs, first, &resources).expect("the first Plugin loads");
    let report = insert_plugin(&mut packs, good::entry, &resources);
    let [failure] = report.failures() else {
        panic!("the Pack name is taken, got {:?}", report.failures());
    };
    assert_eq!(failure.code, ErrorCode::PluginLoadFailed);
    assert_eq!(reason(failure), Some("pack"));
    assert_eq!(failure.facts.get(&ErrorFact::Name), Some(&json!(FAKE_PACK)));
    assert_eq!(
        failure.message,
        "the Pack acme/fake of the Plugin fake was not inserted: Pack `acme/fake` is already in \
         the registry"
    );
    let [plugin] = report.plugins() else {
        panic!("the Plugin loaded, got {:?}", report.plugins());
    };
    assert_eq!(plugin.name(), "fake");
}

#[test]
fn pack_new_refusals_and_non_ok_statuses_fail_instance_without_delete() {
    // 1. Single refusal
    let failure = new_pack(script_pack_new(|call| {
        set_pack_run(call, instance(PACK_TAG));
        refuse(call, "this run has no network")
    }))
    .err()
    .expect("the Plugin refuses");
    assert_eq!(failure.message, "this run has no network");
    assert_eq!(failure.prose, "this run has no network");
    let (unloads, deletes, _, well_formed) = scripted_counts();
    assert_eq!((deletes, unloads, well_formed), (0, 1, true));

    // 2. Second refusal answers misuse while preserving first reason
    let second_status = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&second_status);
    let failure = new_pack(script_pack_new(move |call| {
        refuse(call, "first");
        seen.store(refuse(call, "second") as usize, Ordering::SeqCst);
        RV_ERR_REFUSED
    }))
    .err()
    .expect("the Plugin refuses");
    assert_eq!(failure.message, "first");
    assert_eq!(second_status.load(Ordering::SeqCst), RV_ERR_MISUSE as usize);

    // 3. Non-OK status
    let failure = new_pack(script_pack_new(|call| {
        set_pack_run(call, instance(PACK_TAG));
        add_tool(call, "fetch");
        ODD_STATUS
    }))
    .err()
    .expect("the call fails");
    assert_eq!(
        failure.message,
        "the Plugin fake answered RV_PACK_NEW with status 77"
    );
    assert_eq!(scripted_counts().1, 0);
}

#[test]
fn every_pack_new_misuse_fails_instance_without_deleting_it() {
    type ExtraCase = (&'static str, &'static str, fn(*mut RvCall) -> RvStatus);
    let assert_pack_misuse =
        |label: &str, detail: &str, f: Box<dyn FnMut(*mut RvCall) -> RvStatus>| {
            let seen = Arc::new(AtomicUsize::new(0));
            let seen_clone = Arc::clone(&seen);
            let mut f = f;
            let entry = script_pack_new(move |call| {
                set_pack_run(call, instance(PACK_TAG));
                let status = f(call);
                seen_clone.store(status as usize, Ordering::SeqCst);
                RV_OK
            });
            let failure = new_pack(entry).err().expect(label);
            assert_eq!(
                failure.message,
                format!("the Plugin fake misused the Pack functions: {detail}"),
                "{label}"
            );
            assert_eq!(
                seen.load(Ordering::SeqCst),
                RV_ERR_MISUSE as usize,
                "{label}"
            );
            let (unloads, deletes, _, well_formed) = scripted_counts();
            assert_eq!(deletes, 0, "{label}");
            assert_eq!(unloads, 1, "{label}");
            assert!(well_formed, "{label}");
        };

    for (label, bad_info, detail) in bad_tool_info_cases() {
        assert_pack_misuse(
            label,
            detail,
            Box::new(move |call| add_fake_tool(call, &bad_info)),
        );
    }

    let extra_cases: &[ExtraCase] = &[
        (
            "duplicate tool name",
            "two tools of one Pack instance share a name",
            |call| {
                add_tool(call, "fetch");
                add_tool(call, "fetch")
            },
        ),
        (
            "null tool info",
            "add_tool was handed a NULL info",
            |call| add_tool_as(call, ctx(call), ptr::null()),
        ),
        (
            "misaligned tool info",
            "add_tool was handed a misaligned info",
            |call| add_tool_as(call, ctx(call), ptr::without_provenance(1)),
        ),
        (
            "wrong ctx",
            "a Pack function was handed a ctx other than the open RV_PACK_NEW call's",
            |call| {
                let encoded = default_tool_json("fetch");
                add_tool_as(call, ptr::null_mut(), &tool_info_json(&encoded))
            },
        ),
        (
            "load function during pack_new",
            "a load function was called outside RV_PLUGIN_LOAD",
            |call| describe_with(ctx(call), "acme-url", "1.0.0"),
        ),
    ];
    for &(label, detail, func) in extra_cases {
        assert_pack_misuse(label, detail, Box::new(func));
    }
}

#[test]
fn tool_texts_at_their_bounds_are_accepted() {
    let pack = made(script_pack_new(|call| {
        set_pack_run(call, instance(PACK_TAG));
        let prefix = format!(
            r#"{{"name":"{}","wire_name":"{}","description":"{}","input_schema":{NO_PARAMETERS}}}"#,
            "t".repeat(64),
            "W".repeat(64),
            "d".repeat(RV_MAX_TOOL_TEXT),
        );
        let padding = " ".repeat(RV_MAX_TOOL_JSON - prefix.len());
        let raw = format!("{prefix}{padding}");
        assert_eq!(raw.len(), RV_MAX_TOOL_JSON);
        add_tool_str(call, &raw)
    }));
    let tools = pack.tools();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name(), "t".repeat(64));
    assert_eq!(tools[0].wire_name.as_deref(), Some("W".repeat(64).as_str()));
    assert_eq!(tools[0].description.len(), RV_MAX_TOOL_TEXT);
}
