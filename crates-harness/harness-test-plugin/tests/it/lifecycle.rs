//! One fixture library's whole lifecycle through `insert_plugin_dir`: it is
//! loaded, invoked, unloaded exactly once, and closed where the operating
//! system permits unmapping. The fixture's own counters show the first
//! three, read through a second handle on the library the loader opened;
//! the operating system's already-loaded query shows the last.

use harness_plugin_loader::{HostResources, insert_plugin_dir};
use libloading::Library;
use runvil_plugin::PackRegistry;

use crate::support::{already_loaded, copy_fixture, counter, remove, scratch};

/// What the fixture's three Plugin counters read.
#[derive(Debug, PartialEq, Eq)]
struct Counters {
    /// Successful `RV_PLUGIN_LOAD` calls.
    loads: u32,
    /// `RV_PLUGIN_UNLOAD` calls that freed an instance.
    unloads: u32,
    /// Instances made and not yet dropped.
    live: u32,
}

/// Reads all three counters through `library`.
fn counters(library: &Library) -> Counters {
    Counters {
        loads: counter(library, "loads"),
        unloads: counter(library, "unloads"),
        live: counter(library, "live"),
    }
}

#[test]
fn a_dynamic_observer_restores_a_saved_receipt_without_calling_the_tool() {
    use runvil_plugin::{ReplayCall, ToolCallOrigin};
    use runvil_types::{ToolCaller, ToolId, ToolOutput};

    let dir = scratch("a_dynamic_observer_restores_a_saved_receipt");
    let file = copy_fixture(&dir, "plugin");
    let mut packs = PackRegistry::new();
    let report = insert_plugin_dir(&mut packs, &dir, &HostResources::new());
    assert!(report.failures().is_empty(), "{:?}", report.failures());
    let library = already_loaded(&file).expect("the loader holds the library open");
    let (_, id, factory) = packs.into_entries().next().unwrap();
    let pack = factory.unwrap().new_pack(&id).unwrap();
    let tools = pack.tools();
    let observed: Vec<_> = tools
        .iter()
        .filter(|t| t.observe_replay())
        .map(|t| t.name.as_str())
        .collect();
    assert_eq!(observed, ["steps"]);
    let record = ReplayCall {
        tool: &ToolId::parse("test/steps").unwrap(),
        args: &serde_json::json!({}),
        origin: &ToolCallOrigin::new("Read", ToolCaller::Script),
        model: None,
        result: Some(&Ok(ToolOutput::trusted("3 steps"))),
    };
    pack.observe_replay(record).unwrap();
    let bad = Ok(ToolOutput::trusted("wrong receipt"));
    let error = pack
        .observe_replay(ReplayCall {
            result: Some(&bad),
            ..record
        })
        .unwrap_err();
    assert_eq!(error.prose, "unexpected steps receipt");
    pack.observe_replay(ReplayCall {
        result: None,
        ..record
    })
    .unwrap();
    assert_eq!(counter(&library, "observed"), 1);
    assert_eq!(counter(&library, "steps"), 0);
    drop((pack, report, library));
    remove(&dir);
}

#[test]
fn the_fixture_is_loaded_invoked_unloaded_once_and_closed() {
    let dir = scratch("the_fixture_is_loaded_invoked_unloaded_once_and_closed");
    let file =
        std::path::absolute(copy_fixture(&dir, "plugin")).expect("the working directory is known");
    let mut packs = PackRegistry::new();
    let report = insert_plugin_dir(&mut packs, &dir, &HostResources::new());
    assert!(report.failures().is_empty(), "{:?}", report.failures());
    let [plugin] = report.plugins() else {
        panic!("one Plugin loads, got {:?}", report.plugins());
    };
    assert_eq!(
        format!("{} {}", plugin.name(), plugin.version()),
        "test-plugin 0.1.0",
        "the load described the Plugin, so its entry point was invoked"
    );
    let inserted: Vec<(&str, &str)> = packs
        .list()
        .map(|info| (info.fqn.as_ref(), info.description.as_ref()))
        .collect();
    assert_eq!(
        inserted,
        [("fixture/test", "The loader's test fixture")],
        "the load inserted the fixture's one Pack"
    );

    let library = already_loaded(&file).expect("the loader holds the library open");
    assert_eq!(
        counters(&library),
        Counters {
            loads: 1,
            unloads: 0,
            live: 1
        },
        "one load made one instance, and nothing unloaded it yet"
    );
    drop(report);
    assert_eq!(
        counters(&library),
        Counters {
            loads: 1,
            unloads: 0,
            live: 1
        },
        "the Pack in the registry still holds the Plugin"
    );
    drop(packs);
    assert_eq!(
        counters(&library),
        Counters {
            loads: 1,
            unloads: 1,
            live: 0
        },
        "dropping the last holder sent exactly one unload, which freed the instance"
    );
    drop(library);
    // dyld keeps libraries with thread-local storage mapped after dlclose:
    // https://github.com/rust-lang/rust/issues/47974
    #[cfg(not(target_os = "macos"))]
    assert!(
        already_loaded(&file).is_err(),
        "the library closed once the loader and this test both let go of it"
    );
    remove(&dir);
}
