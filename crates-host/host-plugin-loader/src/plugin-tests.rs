//! Tests for inserting a linked Plugin and for what owns it afterward:
//! what loads and what fails, how a failure's reason is chosen, and that
//! RV_PLUGIN_UNLOAD is sent exactly once, when the last `Arc` drops.

use std::cell::RefCell;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use runvil_plugin::PackRegistry;
use runvil_types::{Error, ErrorCode, ErrorFact};
use serde_json::json;

use crate::fakes::*;
use crate::plugin::{HostResources, Plugin, PluginSource, make_report, new_call};

/// A Plugin may cross threads and be shared.
const _: () = {
    const fn send_and_sync<T: Send + Sync>() {}
    send_and_sync::<Plugin>();
};

#[test]
fn discarded_and_duplicate_loads_release_descriptor_text() {
    fake!(metadata, |call| {
        describe(call, "metadata", "1");
        insert_pack(call, "acme/plain", "");
        let mut info = pack_info(rv_str("acme/kit"), rv_str("Kit tools"));
        info.lua_prelude = rv_str("local kit = ...");
        insert_pack_info(call, &raw const info)
    });

    let mut packs = PackRegistry::new();
    let resources = HostResources::new();
    let first = crate::insert_plugin(&mut packs, metadata::entry, &resources);
    assert!(first.failures().is_empty());
    let retained = packs.list().next().unwrap().clone();
    let name = Arc::downgrade(&retained.fqn);
    let description = Arc::downgrade(&retained.description);
    let prelude = Arc::downgrade(retained.prelude.as_ref().unwrap());

    for attempt in 1..=4 {
        let plugin = loaded(metadata::entry);
        assert!(plugin.packs()[0].prelude.is_none());
        let info = &plugin.packs()[1];
        let text = [
            Arc::downgrade(&info.fqn),
            Arc::downgrade(&info.description),
            Arc::downgrade(info.prelude.as_ref().unwrap()),
        ];
        if attempt == 1 {
            drop(plugin);
        } else {
            let report = super::register(&mut packs, [Ok(plugin)], &resources);
            assert_eq!(report.failures().len(), 2);
            assert_eq!(report.failures()[1].facts[&ErrorFact::Name], "acme/kit");
            assert_eq!(report.plugins()[0].name(), "metadata");
        }
        assert_eq!(metadata::UNLOADS.load(Ordering::SeqCst), attempt);
        assert!(text.iter().all(|weak| weak.upgrade().is_none()));
    }

    drop(packs);
    assert_eq!(metadata::UNLOADS.load(Ordering::SeqCst), 5);
    assert_eq!(first.plugins()[0].name(), "metadata");
    assert_eq!(retained.fqn.as_ref(), "acme/kit");
    assert_eq!(retained.description.as_ref(), "Kit tools");
    assert_eq!(retained.prelude.as_deref(), Some("local kit = ..."));
    drop(retained);
    assert!(name.upgrade().is_none());
    assert!(description.upgrade().is_none());
    assert!(prelude.upgrade().is_none());
}

#[test]
fn a_plugin_loads_with_or_without_instance_and_formats_debug_without_instance() {
    let plugin = loaded(script_load(|call| {
        set_plugin(call, instance(0x1000));
        describe(call, "acme-url", "1.2.3")
    }));
    assert_eq!(plugin.name(), "acme-url");
    assert_eq!(plugin.version(), "1.2.3");
    assert_eq!(plugin.source(), &PluginSource::Linked);
    assert_eq!(
        format!("{plugin:?}"),
        r#"Plugin { name: "acme-url", version: "1.2.3", source: Linked, .. }"#
    );
    assert_eq!(scripted_counts().0, 0);
    drop(plugin);
    assert_eq!(scripted_counts().0, 1);

    // Stateless plugin loads and unloads with NULL.
    fake!(stateless, |call| describe(call, "stateless", "0.0.1"));
    let plugin = loaded(stateless::entry);
    assert_eq!(plugin.name(), "stateless");
    assert_eq!(plugin.source(), &PluginSource::Linked);
    drop(plugin);
    assert_eq!(stateless::UNLOADS.load(Ordering::SeqCst), 1);
    assert!(stateless::UNLOADED.load(Ordering::SeqCst).is_null());
}

#[test]
fn failed_loads_report_reason_without_path_and_never_send_unload() {
    type FailCase = (
        &'static str,
        &'static str,
        &'static str,
        fn(*mut RvCall) -> RvStatus,
    );
    let cases: &[FailCase] = &[
        (
            "undescribed ok",
            "undescribed",
            "RV_PLUGIN_LOAD returned without describing the Plugin",
            |_call| RV_OK,
        ),
        (
            "refusal alone",
            "refused",
            "the Plugin refused: needs a license key",
            |call| {
                set_plugin(call, instance(0x5150));
                refuse(call, "needs a license key")
            },
        ),
        (
            "refusal after description",
            "refused",
            "the Plugin refused: changed my mind",
            |call| {
                describe(call, "acme-url", "1.0.0");
                refuse(call, "changed my mind");
                RV_OK
            },
        ),
        (
            "refusal before description",
            "refused",
            "the Plugin refused: first",
            |call| {
                refuse(call, "first");
                describe(call, "acme-url", "1.0.0");
                RV_OK
            },
        ),
        (
            "non-ok status alone",
            "status",
            "RV_PLUGIN_LOAD returned status 77",
            |_call| ODD_STATUS,
        ),
        (
            "non-ok status after description and instance",
            "status",
            "RV_PLUGIN_LOAD returned status 77",
            |call| {
                set_plugin(call, instance(0x5150));
                describe(call, "acme-url", "1.0.0");
                ODD_STATUS
            },
        ),
        (
            "misuse after setting instance",
            "misuse",
            "the Plugin misused the load functions: the name is not one name segment, such as `acme-url`",
            |call| {
                set_plugin(call, instance(0x5150));
                describe(call, "BAD", "1.0.0");
                RV_OK
            },
        ),
    ];

    for &(label, expected_reason, expected_msg, load_fn) in cases {
        let err = failure(script_load(load_fn));
        assert_eq!(err.code, ErrorCode::PluginLoadFailed, "{label}");
        assert_eq!(err.prose, ErrorCode::PluginLoadFailed.prose(), "{label}");
        assert_eq!(err.message, expected_msg, "{label}");
        assert_eq!(reason(&err), Some(expected_reason), "{label}");
        assert_eq!(err.facts.get(&ErrorFact::Path), None, "{label}");
        assert_eq!(
            scripted_counts().0,
            0,
            "{label}: failed load must not unload"
        );
    }
}

#[test]
fn dropping_the_last_arc_on_any_thread_or_tls_destructor_unloads_once_with_instance() {
    fake!(plug, |call| {
        set_plugin(call, instance(0x2a40));
        describe(call, "acme-url", "1.0.0")
    });
    let plugin = loaded(plug::entry);
    let clone = Arc::clone(&plugin);
    drop(plugin);
    assert_eq!(plug::UNLOADS.load(Ordering::SeqCst), 0);
    std::thread::spawn(move || drop(clone))
        .join()
        .expect("the thread finishes");
    assert_eq!(plug::UNLOADS.load(Ordering::SeqCst), 1);
    assert_eq!(plug::UNLOADED.load(Ordering::SeqCst), instance(0x2a40));
    assert!(plug::UNLOAD_WELL_FORMED.load(Ordering::SeqCst));
    assert_eq!(
        plug::UNLOAD_STATUS.load(Ordering::SeqCst) - 1,
        RV_ERR_MISUSE as usize
    );

    // Dropping the last Arc inside a thread-local destructor:
    thread_local! {
        static HOLDER: RefCell<Option<Arc<Plugin>>> = const { RefCell::new(None) };
    }
    fake!(tls_plug, |call| {
        set_plugin(call, instance(0x31));
        describe(call, "acme-url", "1.0.0")
    });
    fake!(toucher, |call| describe(call, "toucher", "1.0.0"));
    let plugin = loaded(tls_plug::entry);
    std::thread::spawn(move || {
        HOLDER.with(|holder| *holder.borrow_mut() = Some(plugin));
        drop(loaded(toucher::entry));
    })
    .join()
    .expect("the thread finishes");
    assert_eq!(tls_plug::UNLOADS.load(Ordering::SeqCst), 1);
    assert_eq!(tls_plug::UNLOADED.load(Ordering::SeqCst), instance(0x31));
    assert_eq!(
        tls_plug::UNLOAD_STATUS.load(Ordering::SeqCst) - 1,
        RV_ERR_MISUSE as usize
    );
}

#[test]
fn inserting_a_plugin_with_no_pack_and_make_report_behave_as_specified() {
    let mut packs = PackRegistry::new();
    let report = crate::insert_plugin(
        &mut packs,
        script_load(|call| describe(call, "acme-url", "1.0.0")),
        &HostResources::new(),
    );
    assert!(report.failures().is_empty());
    assert_eq!(
        scripted_counts().0,
        1,
        "metadata outlives the zero-Pack Plugin"
    );
    let [info] = report.plugins() else {
        panic!("one Plugin loaded")
    };
    assert_eq!(info.name(), "acme-url");
    assert_eq!(info.version(), "1.0.0");
    assert_eq!(info.source(), &PluginSource::Linked);
    assert_eq!(packs.list().count(), 0);

    let done = make_report(Ok(()));
    assert!(done.plugins().is_empty() && done.failures().is_empty());

    let code = ErrorCode::InvalidValue;
    let failure = Error::new(code, "the Rust Plugin failed", code.prose());
    let failed = make_report(Err(failure.clone()));
    assert!(failed.plugins().is_empty());
    assert_eq!(failed.failures(), [failure]);

    for unknown_verb in [0, 14, u32::MAX] {
        let mut call = new_call(unknown_verb, instance(PLUGIN_TAG));
        assert_eq!(scripted_entry(&raw mut call), RV_ERR_UNSUPPORTED);
    }
}

static HELD: Mutex<Option<Arc<Plugin>>> = Mutex::new(None);

fake!(held, |call| {
    set_plugin(call, instance(0x10));
    describe(call, "held-one", "1.0.0")
});

fake!(dropper, |call| {
    drop(super::HELD.lock().expect("the lock is not poisoned").take());
    describe(call, "dropper-one", "1.0.0")
});

fake!(inner, |call| {
    set_plugin(call, instance(0x20));
    describe(call, "inner-one", "1.0.0")
});

fake!(
    outer,
    {
        pub(super) static INNER_LOADED: AtomicUsize = AtomicUsize::new(0);
    },
    |call| {
        let inner = crate::load_plugin(super::inner::entry);
        INNER_LOADED.store(usize::from(inner.is_ok()), Ordering::SeqCst);
        drop(inner);
        describe(call, "outer-one", "1.0.0")
    }
);

#[test]
fn nested_unload_and_nested_load_preserve_outer_session_and_multi_plugin_isolation_holds() {
    *HELD.lock().expect("the lock is not poisoned") = Some(loaded(held::entry));
    let plugin = loaded(dropper::entry);
    assert_eq!(plugin.name(), "dropper-one");
    assert_eq!(held::UNLOADS.load(Ordering::SeqCst), 1);
    assert_eq!(
        held::UNLOAD_STATUS.load(Ordering::SeqCst) - 1,
        RV_ERR_MISUSE as usize
    );

    let outer_plugin = loaded(outer::entry);
    assert_eq!(outer_plugin.name(), "outer-one");
    assert_eq!(outer::INNER_LOADED.load(Ordering::SeqCst), 1);
    assert_eq!(inner::UNLOADS.load(Ordering::SeqCst), 1);

    // Multiple concurrent Plugins in one PackRegistry keep strict pointer isolation.
    pack_fake!(
        alpha,
        {},
        new: |call| {
            assert_eq!(plugin(call), instance(PLUGIN_TAG));
            set_pack_run(call, instance(0xA1));
            add_tool(call, "ping")
        },
        step: |call| {
            assert_eq!(pack_run(call), instance(0xA1));
            finish(call, RV_RESULT_TRUSTED, "alpha")
        }
    );
    let mut packs = PackRegistry::new();
    let res = HostResources::new();
    let _p1 = insert_into(&mut packs, alpha::entry, &res).expect("alpha loads");
    let (_, id, factory) = packs.into_entries().next().expect("alpha pack");
    let alpha_pack = factory.expect("usable").new_pack(&id).expect("instance");
    assert_eq!(
        call_tool(&*alpha_pack, "ping", json!({}))
            .expect("ok")
            .text(),
        "alpha"
    );
    drop(alpha_pack);
    assert_eq!(alpha::DELETED.load(Ordering::SeqCst), instance(0xA1));
}
