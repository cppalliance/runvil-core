use std::sync::Barrier;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use tempfile::TempDir;

use super::*;
use crate::plugins::PluginTier;

fn has_pack(set: &runvil_harness::PluginSet, name: &str) -> bool {
    set.packs().any(|pack| *pack.fqn == *name)
}

#[test]
fn both_plugin_sets_only_mark_opted_in_builtins_stateless() {
    let selection = Selection::new(Vec::new(), true).unwrap();
    let installed = selection.install(HostResources::new()).unwrap();
    let selected = PluginSets::default().select(&selection).unwrap();
    for (approved, started) in [(&installed, true), (&selected, false)] {
        let plugins = approved.set.plugins();
        let stateless: BTreeSet<_> = approved
            .set
            .plugin_slots()
            .filter(|(slot, _)| approved.stateless_slots.contains(slot))
            .map(|(_, plugin)| plugin.name())
            .collect();
        assert_eq!(stateless.len(), approved.stateless_slots.len());
        assert_eq!(stateless, BTreeSet::from(["std", "web", "urls", "lexical"]));
        assert_eq!(plugins.iter().any(|p| p.name() == "mcp"), started);
        assert!(plugins.iter().any(|p| p.name() == "rag"));
    }
}

#[test]
fn selected_rag_uses_the_original_installation_slot() {
    let selection = Selection::new(Vec::new(), true).unwrap();
    let approved = PluginSets::default().select(&selection).unwrap();
    let (slot, plugin) = approved.set.pack_plugin("rag").unwrap();
    assert_ne!(slot, 0);
    let selected = approved
        .set
        .attach_selected(&["rag".into()], &HostResources::new())
        .unwrap();
    let view = selected.plugin_set();
    let (winner, retained) = view.pack_plugin("rag").unwrap();
    assert_eq!(winner, slot);
    assert!(Arc::ptr_eq(retained, plugin));
    assert!(super::super::rag::restores(view, slot));
    assert!(!super::super::rag::restores(view, 0));
    assert!(view.attach().pack_state("std").is_none());
}

mod lifecycle;

#[test]
fn only_fresh_loads_read_the_supplied_environment() {
    let selection = Selection::new(Vec::new(), true).unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let mut resources = HostResources::new();
    let count = reads.clone();
    resources
        .provide("vendor/probe", move || {
            count.fetch_add(1, Ordering::Relaxed);
            Some(Value::Bool(true))
        })
        .unwrap();
    let installed = selection.install(resources.clone()).unwrap();
    assert!(reads.swap(0, Ordering::Relaxed) > 0);
    let cache = PluginSets::default();
    let reused = cache.select(&selection).unwrap();
    let plugin = reused.set.pack_plugin("std").unwrap().1;
    assert!(!Arc::ptr_eq(
        plugin,
        installed.set.pack_plugin("std").unwrap().1
    ));
    let (set, _) = PluginSet::builder()
        .with_resources(resources)
        .with_loaded_plugin(plugin.clone())
        .build();
    assert!(Arc::ptr_eq(plugin, set.pack_plugin("std").unwrap().1));
    assert_eq!(reads.load(Ordering::Relaxed), 0);
    let _attached = set.attach();
    assert_eq!(reads.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn replay_refuses_a_shadowing_file_even_with_the_shipped_name_and_version() {
    use crate::{JournalOptions, PluginOptions, ReplaySpec, RunOutcome, RunRequest};
    use runvil_harness_journal::{ForkPoint, StopCondition};
    use std::fs;

    let root = TempDir::new().unwrap();
    let dir = root.path().join("plugins");
    fs::create_dir(&dir).unwrap();
    let file = dir.join(format!("test.{}", std::env::consts::DLL_EXTENSION));
    fs::write(&file, b"preloaded by identity").unwrap();
    let runtime = SharedRuntime::new().open_host_scope();
    // Install the same descriptor as the shipped Std under a file identity.
    // The ordinary linked Std is loaded second and loses its Pack slot.
    runtime
        .plugins
        .load(&Identity::Library(file.canonicalize().unwrap()), || {
            load_plugin(runvil_plugin_sdk::entry::<std_plugin::Std>)
        })
        .unwrap();
    let prompt = root.path().join("test.md");
    fs::write(
        &prompt,
        "\
---\nname: shadow\ndescription: Shadowed pack\nrunvil: 0\nuses: [std]\n---\n\n\
## First\n\n```lua\ntools.call('std/write', {path='/note', contents='original'})\n```\n\n\
## Second\n\n```lua\n\
local ok, err = pcall(tools.call, 'std/write', {path='/note', contents='unsafe'})\n\
if ok then return 'executed' end\n\
return tostring(err)\n```\n",
    )
    .unwrap();
    let mut request = RunRequest {
        prompt: Some(prompt),
        workdir: Some(root.path().into()),
        plugins: PluginOptions {
            dirs: vec![dir],
            no_user: true,
            no_system: true,
            ..Default::default()
        },
        journal: JournalOptions {
            journal: Some(root.path().join("run.db")),
            stop: Some(StopCondition::AfterSection {
                section: "First".into(),
                task_id: None,
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    request.model.offline = true;
    let RunOutcome::Paused { run_id, .. } = runtime.execute(request.clone()).await.unwrap() else {
        panic!("expected pause");
    };
    let note = root.path().join("note");
    assert_eq!(fs::read_to_string(&note).unwrap(), "original");
    fs::write(&note, "outside").unwrap();
    request.prompt = None;
    request.journal.stop = None;
    let mut parent = run_id;
    for _ in 0..2 {
        request.journal.replay = Some(ReplaySpec {
            parent_run_id: parent,
            fork_point: ForkPoint::PauseOrEnd,
        });
        let RunOutcome::Completed {
            output: Some(text),
            run_id: Some(child),
            ..
        } = runtime.execute(request.clone()).await.unwrap()
        else {
            panic!("expected caught refusal");
        };
        assert!(text.contains("Plugin") && text.contains("state"), "{text}");
        assert_eq!(fs::read_to_string(&note).unwrap(), "outside");
        parent = child;
    }
}

struct OtherWeb;
impl runvil_plugin_sdk::Plugin for OtherWeb {
    const NAME: &'static str = <web_plugin::Web as runvil_plugin_sdk::Plugin>::NAME;
    const VERSION: &'static str = "123.0.0";
    const PACKS: &'static [runvil_plugin_sdk::PackInfo] =
        <web_plugin::Web as runvil_plugin_sdk::Plugin>::PACKS;

    fn load(_resources: &str) -> Result<Self, runvil_plugin_sdk::Refusal> {
        Ok(Self)
    }
}

#[test]
fn rejected_selections_keep_loads_without_pinning_any_versions() {
    let app = SharedRuntime::new();
    let file = DiscoveredPluginFile {
        path: PathBuf::from("different-version"),
        tier: PluginTier::PromptDir,
    };
    let id = Identity::Library(file.path.clone());
    let loaded = app
        .plugins
        .load(&id, || load_plugin(runvil_plugin_sdk::entry::<OtherWeb>))
        .unwrap();
    let weak = Arc::downgrade(&loaded);
    drop(loaded);
    let mixed = Selection {
        files: vec![file.clone()],
        load_builtins: true,
    };
    // Even though registration shadows the linked Web Pack, both loads
    // must agree on the version before this selection can be used.
    let first = app.open_host_scope();
    let Err(errors) = first.host_for(&mixed) else {
        panic!("expected version conflict")
    };
    assert_eq!(errors[0].code, ErrorCode::PluginLoadFailed);
    assert!(errors[0].message.contains("123.0.0"));
    assert!(errors[0].message.contains("linked"));
    assert!(app.plugins.select(&mixed).is_err());
    assert!(app.plugins.versions.lock().unwrap().is_empty());

    let clean = Selection {
        files: Vec::new(),
        load_builtins: true,
    };
    let other = app.open_host_scope();
    let (_, approved) = other.host_for(&clean).unwrap();
    assert_eq!(approved.active.len(), 6);
    assert!(
        runvil_harness::help(
            &approved.set,
            &[runvil_harness::HelpScope::from("web/search")]
        )
        .unwrap()
        .contains("web/search")
    );

    let only = Selection {
        files: vec![file],
        load_builtins: false,
    };
    let Err(errors) = app.plugins.select(&only) else {
        panic!("expected previously approved version to win")
    };
    assert_eq!(errors[0].facts[&ErrorFact::Path], "different-version");
    let cached = app.plugins.load(&id, || panic!("must not reload")).unwrap();
    assert!(Arc::ptr_eq(&weak.upgrade().unwrap(), &cached));
}

#[test]
fn closed_scope_and_failed_registration_cannot_publish_versions() {
    let app = SharedRuntime::new();
    let closed = app.open_host_scope();
    closed.close_host_scope();
    let clean = Selection {
        files: Vec::new(),
        load_builtins: true,
    };
    assert!(closed.host_for(&clean).is_err());
    assert!(
        closed
            .render_help(&crate::PluginOptions::default(), &[])
            .is_err()
    );
    assert!(app.plugins.loads.lock().unwrap().is_empty());

    let file = DiscoveredPluginFile {
        path: PathBuf::from("duplicate"),
        tier: PluginTier::ExplicitFile,
    };
    app.plugins
        .load(&Identity::Library(file.path.clone()), || {
            load_plugin(runvil_plugin_sdk::entry::<OtherWeb>)
        })
        .unwrap();
    let duplicate = Selection {
        files: vec![file.clone(), file],
        load_builtins: false,
    };
    assert!(app.plugins.select(&duplicate).is_err());
    assert!(app.plugins.versions.lock().unwrap().is_empty());
    assert!(app.host_for(&clean).is_ok());
}

#[test]
fn concurrent_first_load_runs_once_and_outlives_hosts() {
    let sets = PluginSets::default();
    let count = AtomicUsize::new(0);
    let start = Barrier::new(8);
    let loaded = thread::scope(|scope| {
        let threads: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    start.wait();
                    sets.load(&Identity::Linked(TypeId::of::<std_plugin::Std>()), || {
                        count.fetch_add(1, Ordering::SeqCst);
                        load_plugin(runvil_plugin_sdk::entry::<std_plugin::Std>)
                    })
                    .unwrap()
                })
            })
            .collect();
        threads
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert!(loaded.iter().all(|plugin| Arc::ptr_eq(&loaded[0], plugin)));
    let weak = Arc::downgrade(&loaded[0]);
    drop(loaded);
    let selection = Selection {
        files: Vec::new(),
        load_builtins: true,
    };
    let run = sets.select(&selection).unwrap();
    assert!(Arc::ptr_eq(&run.set.plugins()[0], &weak.upgrade().unwrap()));
    assert!(Arc::ptr_eq(&run, &sets.select(&selection).unwrap()));
    assert!(!has_pack(&run.set, "runvil/cli"));
    drop(run);
    assert!(weak.upgrade().is_some());
    drop(sets);
    assert!(weak.upgrade().is_none());
}

#[test]
fn host_sharing_requires_both_an_open_scope_and_the_same_selection() {
    let app = SharedRuntime::new();
    let first = app.open_host_scope();
    let other = app.open_host_scope();
    let selection = Selection {
        files: Vec::new(),
        load_builtins: true,
    };
    let acquire = |rt: &SharedRuntime, key: &Selection| rt.host_for(key).map(|pair| pair.0);
    let active = acquire(&first, &selection).unwrap();
    let second = acquire(&other, &selection).unwrap();
    assert!(Arc::ptr_eq(
        &active,
        &acquire(&first.clone(), &selection).unwrap()
    ));
    assert!(!Arc::ptr_eq(&active, &second));
    assert!(!Arc::ptr_eq(
        &acquire(&app, &selection).unwrap(),
        &acquire(&app, &selection).unwrap()
    ));
    let empty = Selection {
        files: Vec::new(),
        load_builtins: false,
    };
    assert!(!Arc::ptr_eq(&active, &acquire(&first, &empty).unwrap()));

    let weak = Arc::downgrade(&active);
    let stale = first.clone();
    first.close_host_scope();
    assert!(acquire(&stale, &selection).is_err());
    assert!(weak.upgrade().is_some());
    drop(active);
    assert!(weak.upgrade().is_none());
    assert!(Arc::ptr_eq(&second, &acquire(&other, &selection).unwrap()));
}

#[test]
fn canonical_aliases_preserve_allowlist_and_shadow_policy() {
    let sets = PluginSets::default();
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("library");
    std::fs::write(&path, []).unwrap();
    std::fs::create_dir(dir.path().join("nested")).unwrap();
    let file = |tier| DiscoveredPluginFile {
        path: dir.path().join("nested").join("..").join("library"),
        tier,
    };
    let explicit = file(PluginTier::ExplicitFile);
    let only = Selection::new(vec![explicit.clone()], false).unwrap();
    assert!(sets.select(&only).is_err());
    // Seed a library slot with a real linked plugin to exercise registration
    // after a failed file load. Both cache layers must permit a retry.
    sets.load(&Identity::Library(path.canonicalize().unwrap()), || {
        load_plugin(runvil_plugin_sdk::entry::<std_plugin::Std>)
    })
    .unwrap();
    let all = Selection::new(vec![file(PluginTier::PromptDir)], true).unwrap();
    let full = sets.select(&all).unwrap();
    assert_eq!(full.active.len(), 6);
    let approved = sets.select(&only).unwrap();
    assert_eq!(approved.active.len(), 1);
    assert!(!has_pack(&approved.set, "runvil/web"));
    assert!(Arc::ptr_eq(
        &approved.set.plugins()[0],
        &full.set.plugins()[0]
    ));
    let lower = Selection::new(vec![explicit.clone(), file(PluginTier::CliDir)], false).unwrap();
    let shadow = sets.select(&lower).unwrap();
    assert_eq!(shadow.active.len(), 1);
    assert!(shadow.warnings[0].contains("shadowed duplicate plugin"));
    let duplicate = Selection::new(vec![explicit.clone(), explicit], false).unwrap();
    assert!(sets.select(&duplicate).is_err());
}
