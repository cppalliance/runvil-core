//! One fixture library's whole lifecycle through `PluginSet`: it is
//! loaded, invoked, unloaded exactly once, and closed where the operating
//! system permits unmapping. The fixture's own counters show the first
//! three, read through a second handle on the library the loader opened;
//! the operating system's already-loaded query shows the last.

use libloading::Library;
use runvil_harness::PluginSet;
use runvil_harness::harness::HostResources;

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

#[tokio::test]
async fn a_dynamic_observer_restores_a_saved_receipt_without_calling_the_tool() {
    use runvil_harness::plugin::ReplayCall;
    use runvil_types::{ToolCallOrigin, ToolCaller, ToolId, ToolOutput};

    let dir = scratch("a_dynamic_observer_restores_a_saved_receipt");
    let file = copy_fixture(&dir, "plugin");
    let (set, reports) = PluginSet::builder().with_plugin_dir(&dir).build();
    let [report] = reports.as_slice() else {
        panic!("expected one directory report")
    };
    assert!(report.failures().is_empty(), "{:?}", report.failures());
    let library = already_loaded(&file).expect("the loader holds the library open");
    let mut run = set.attach().begin_run(HostResources::new());
    let pack = run.pack("fixture/test").await.unwrap();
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
    drop((pack, run, set, reports, library));
    remove(&dir);
}

#[test]
fn the_fixture_is_loaded_invoked_unloaded_once_and_closed() {
    let dir = scratch("the_fixture_is_loaded_invoked_unloaded_once_and_closed");
    let file =
        std::path::absolute(copy_fixture(&dir, "plugin")).expect("the working directory is known");
    let (set, reports) = PluginSet::builder().with_plugin_dir(&dir).build();
    let [report] = reports.as_slice() else {
        panic!("expected one directory report")
    };
    assert!(report.failures().is_empty(), "{:?}", report.failures());
    let [plugin] = report.plugins() else {
        panic!("one Plugin loads, got {:?}", report.plugins());
    };
    assert_eq!(
        format!("{} {}", plugin.name(), plugin.version()),
        "test-plugin 0.1.0",
        "the load described the Plugin, so its entry point was invoked"
    );
    let inserted: Vec<(&str, &str)> = set
        .packs()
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
    drop(reports);
    assert_eq!(
        counters(&library),
        Counters {
            loads: 1,
            unloads: 0,
            live: 1
        },
        "the set still holds the Plugin"
    );
    drop(set);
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
