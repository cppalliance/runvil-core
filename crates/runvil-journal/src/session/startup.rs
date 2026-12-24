//! Capture the parsed program before the recorder opens a row. The Harness
//! supplies the effective catalog and prepared Packs before the first step.
//! For a private memory volume, rebuild successful tool changes in isolation.
//! The driver still supplies the recorded file receipts during replay.
//! `config.vfs` identifies a fresh default (`memory`) or caller-owned files
//! (`external`). `vfs_from`, when present, is the first record of the private
//! volume after a change of backend.

use std::collections::{BTreeMap, HashMap};
use std::iter;
use std::num::{NonZeroU32, NonZeroUsize};
use std::sync::{MutexGuard, PoisonError};

use runvil::effect::{EffectAnswer, VfsReceipt};
use runvil::harness::{RecordKind, RunId, RunModels, make_recorder_error};
use runvil::model::{ModelId, ModelInfo, ModelRole};
use runvil::vfs::{Origin, VfsRef};
use runvil::{Error, Prompt, RunControl, RunSetup, Timestamp};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Session, Shared};
use crate::db::Stored;
use crate::error::JournalError;
use crate::history_codec::{self, decode_models, encode_models};
use crate::vfs;

impl Session {
    /// Attach the Host's nonsecret launch metadata under `agent`. The Host
    /// supplies only public settings and identities, never resource values,
    /// credentials or the environment. The journal stores this value verbatim.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError::Begun`] once the Harness has started, or
    /// [`JournalError::Corrupt`] if the saved manifest is malformed.
    pub fn set_metadata(&self, metadata: Value) -> Result<(), JournalError> {
        let state = self.shared.state();
        if state.control.is_some() || state.begun {
            return Err(JournalError::Begun);
        }
        let mut raw = self.shared.startup_manifest();
        if !raw.is_null() && !raw.is_object() {
            return Err(JournalError::Corrupt("invalid startup manifest".into()));
        }
        raw["agent"] = metadata;
        Ok(())
    }

    /// Returns the saved role assignments and ordered catalog for preflight.
    /// A fresh run or a fork at record zero resolves its own models.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if the history needs a missing or invalid snapshot.
    pub fn recorded_models(&self) -> Result<Option<RunModels>, Error> {
        self.shared.saved_models()
    }

    /// Number of records selected for replay, independent of driver progress.
    #[must_use]
    pub fn replayed_prefix_len(&self) -> usize {
        self.shared.progress.borrow().total
    }
}

impl Shared {
    fn startup_manifest(&self) -> MutexGuard<'_, Value> {
        self.manifest.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn has_prefix(&self) -> bool {
        self.replayed_prefix_len() != 0 || !self.stops.is_empty()
    }

    pub(super) fn restores_config(&self) -> bool {
        // A resume can have saved settings even before its first record.
        // A fork at record zero starts with fresh choices.
        self.resume_stamp.is_some() || self.has_prefix()
    }

    pub(super) fn start_program(
        &self,
        control: RunControl,
        prompt: &Prompt,
        setup: &mut RunSetup,
    ) -> Result<Option<Timestamp>, Error> {
        let mut state = self.state();
        if state.control.is_some() || state.begun {
            return Err(make_recorder_error(JournalError::Begun));
        }
        state.control = Some(control);
        // A refusal here precedes begin_run, so the recorder cannot settle
        // waiters on our behalf.
        self.capture_program(prompt, setup, &state.old)
            .inspect_err(|_| {
                self.progress
                    .send_modify(|progress| progress.diverged = true);
            })?;
        Ok(state.started_at)
    }

    fn capture_program(
        &self,
        prompt: &Prompt,
        setup: &mut RunSetup,
        prefix: &[Stored],
    ) -> Result<(), Error> {
        if setup.args != self.launch.args {
            return Err(make_recorder_error(
                "setup arguments differ from the launch",
            ));
        }
        // linked() is already the complete transitive closure, keyed by
        // finder name. Never normalize or ask the finder for the file again.
        let sources: Value = iter::once(prompt)
            .chain(prompt.linked().map(AsRef::as_ref))
            .map(|file| (file.file().to_owned(), Value::from(file.source())))
            .collect();
        let fork = self.is_fork();
        let copy_pending = fork && self.has_prefix();
        let mut raw = self.startup_manifest();
        let restore = self.restores_config();
        if restore {
            let models = previous_models(&raw, self.has_prefix())?;
            if !fork && (raw["entry"] != prompt.file() || raw["sources"] != sources) {
                return Err(make_recorder_error(
                    "resume requires the recorded prompt graph; fork to edit a prompt",
                ));
            }
            restore_config(setup, &raw["config"], models.as_ref())?;
        }

        // A fork needs the parent's expected models and Packs for validation,
        // but becomes ready only after its own Packs pass preparation.
        let prepared = restore && raw["ready"] == true;
        let mut next = json!({
            "version": 1,
            "entry": prompt.file(),
            "ready": prepared && !fork,
            "copy_pending": copy_pending,
            "config": config(setup),
            "agent": null,
            "models": null,
            "packs": null,
        });
        next["sources"] = sources;
        prepare_files(setup, prefix, &raw, &mut next["config"])?;
        // The stamp is needed until begin_run rechecks the parent. Keep the
        // child's cutoffs, but never inherit the parent's terminal snapshot.
        for key in ["agent", "parent_stamp", "requested_cutoff", "actual_cutoff"] {
            if let Some(value) = raw.get_mut(key) {
                next[key] = value.take();
            }
        }
        if prepared {
            next["models"] = raw["models"].take();
            next["packs"] = raw["packs"].take();
        }
        *raw = next;
        Ok(())
    }

    pub(super) fn saved_models(&self) -> Result<Option<RunModels>, Error> {
        let started = self.state().control.is_some();
        let raw = self.startup_manifest();
        if !started {
            return if self.restores_config() {
                previous_models(&raw, self.has_prefix())
            } else {
                Ok(None)
            };
        }
        if raw["ready"] == true || (self.is_fork() && raw["copy_pending"] == true) {
            return decode_models(&raw["models"]).map(Some);
        }
        if self.has_prefix() {
            return Err(incomplete());
        }
        Ok(None)
    }

    pub(super) async fn prepare_program(
        &self,
        run: RunId,
        models: &RunModels,
        packs: Value,
    ) -> Result<(), Error> {
        let models = encode_models(models)?;
        let mut raw = self.startup_manifest().clone();
        if raw["ready"] == true || raw["copy_pending"] == true {
            if raw["models"] != models {
                return Err(make_recorder_error("recorded models or roles changed"));
            }
            if raw["packs"] != packs {
                return Err(make_recorder_error(
                    "prepared Plugins or Packs differ from the recorded run",
                ));
            }
        }
        raw["models"] = models;
        raw["packs"] = packs;
        raw["ready"] = Value::Bool(true);
        self.db
            .lock()
            .await
            .set_manifest(run.get(), &raw)
            .map_err(make_recorder_error)?;
        *self.startup_manifest() = raw;
        self.arm_stall();
        Ok(())
    }
}

fn prepare_files(
    setup: &mut RunSetup,
    prefix: &[Stored],
    saved: &Value,
    config: &mut Value,
) -> Result<(), Error> {
    // An explicit mount, a populated handle or a live workdir proxy belongs
    // to the caller. Never probe it or use it to apply historical changes.
    if !setup.vfs.is_fresh_default() || saved["agent"]["policy"]["vfs"] == "workdir" {
        config["vfs"] = Value::from("external");
        return Ok(());
    }
    config["vfs"] = Value::from("memory");
    let previous = &saved["config"];
    // When an external prefix is followed by a fresh memory suffix, only
    // that suffix belongs to the memory volume on a subsequent replay.
    let first = if prefix.is_empty() || previous["vfs"] != "memory" {
        prefix.len()
    } else if let Some(offset) = previous.get("vfs_from") {
        usize::try_from(offset.as_u64().ok_or_else(incomplete)?)
            .map_err(|_| incomplete())?
            .min(prefix.len())
    } else {
        0
    };
    if first != 0 {
        config["vfs_from"] = Value::from(first);
    }
    if first < prefix.len() {
        setup.vfs = rebuild_memory(&prefix[first..])?;
    }
    Ok(())
}

fn rebuild_memory(records: &[Stored]) -> Result<VfsRef, Error> {
    let files = VfsRef::default();
    let access = files
        .acquire(Origin::new("journal memory reconstruction"))
        .map_err(make_recorder_error)?;
    // The cut was validated by the journal. Pair only tool mutations here:
    // Lua store operations run inline and read results are replayed as data.
    let mut pending = HashMap::new();
    let invalid = || make_recorder_error("incomplete private file mutation");
    for row in records {
        let record = &row.record;
        if record.kind == RecordKind::Effect
            && let Some(file) = record.payload.get("Vfs")
            && file.get("call").is_some()
            && !vfs::is_read(&file["op"])
        {
            let id = record.effect_id.ok_or_else(invalid)?;
            if pending.insert(id, &file["op"]).is_some() {
                return Err(invalid());
            }
        }
        if record.kind != RecordKind::Answer {
            continue;
        }
        let Some(op) = record.effect_id.and_then(|id| pending.remove(&id)) else {
            continue;
        };
        match history_codec::restore(row)? {
            EffectAnswer::VfsReceipt(Err(_)) => continue,
            EffectAnswer::VfsReceipt(Ok(VfsReceipt::Done)) => {}
            _ => return Err(invalid()),
        }
        let op = vfs::op(op).ok_or_else(invalid)?;
        access.perform(&op).map_err(|error| {
            make_recorder_error(format!("cannot rebuild private files: {}", error.tag()))
        })?;
    }
    if !pending.is_empty() {
        return Err(invalid());
    }
    access.close().map_err(make_recorder_error)?;
    Ok(files)
}

fn incomplete() -> Error {
    make_recorder_error("incomplete or incompatible journal startup manifest")
}

fn previous_models(raw: &Value, required: bool) -> Result<Option<RunModels>, Error> {
    if raw["version"] != 1 || raw["copy_pending"] != false {
        return Err(incomplete());
    }
    match raw["ready"].as_bool() {
        Some(true) if raw["packs"].is_object() => decode_models(&raw["models"]).map(Some),
        Some(false) if !required => Ok(None),
        _ => Err(incomplete()),
    }
}

fn identity(id: &ModelId) -> Value {
    json!({"server": id.server(), "name": id.name()})
}

fn config(setup: &RunSetup) -> Value {
    let roles: Value = setup
        .role_models
        .iter()
        .map(|(role, id)| (role.as_str().to_owned(), identity(id)))
        .collect();
    let limits = setup.limits;
    json!({
        "journal_version": env!("CARGO_PKG_VERSION"),
        "selected_model": setup.selected_model.as_ref().map(identity),
        "role_models": roles,
        "limits": {
            "max_tool_iterations": limits.max_tool_iterations,
            "tool_iterations_ceiling": limits.tool_iterations_ceiling,
            "max_concurrency": limits.max_concurrency,
            "max_idle_tasks": limits.max_idle_tasks,
            "lua_memory_bytes": limits.lua_memory_bytes,
        },
        "max_tool_calls_in_flight": setup.max_tool_calls_in_flight,
        "has_user": setup.has_user,
        "streaming": setup.streaming.is_some(),
        "resource_override": setup.resources.is_some(),
    })
}

#[derive(Deserialize)]
struct Limits {
    max_tool_iterations: NonZeroU32,
    tool_iterations_ceiling: NonZeroU32,
    max_concurrency: NonZeroUsize,
    max_idle_tasks: NonZeroUsize,
    lua_memory_bytes: NonZeroUsize,
}

#[derive(Deserialize)]
struct Settings {
    limits: Limits,
    max_tool_calls_in_flight: NonZeroUsize,
    has_user: bool,
    role_models: BTreeMap<ModelRole, Requested>,
    selected_model: Option<Requested>,
}

#[derive(Deserialize)]
struct Requested {
    server: String,
    name: String,
}

impl Requested {
    fn id(self) -> Result<ModelId, Error> {
        ModelId::new(self.server, self.name).map_err(|_| incomplete())
    }
}

fn restore_config(
    setup: &mut RunSetup,
    config: &Value,
    models: Option<&RunModels>,
) -> Result<(), Error> {
    // A null selection means the Harness may pick the catalog's first
    // model. Reject a missing field instead of guessing that intent.
    if config.get("selected_model").is_none() {
        return Err(incomplete());
    }
    let saved = Settings::deserialize(config).map_err(|_| incomplete())?;
    let selected = saved.selected_model.map(Requested::id).transpose()?;
    let roles = saved
        .role_models
        .into_iter()
        .map(|(role, model)| Ok((role, model.id()?)))
        .collect::<Result<BTreeMap<_, _>, Error>>()?;
    let mut effective = roles.clone();
    let first = models.and_then(|(_, catalog)| catalog.models().first());
    if let Some(default) = selected.as_ref().or_else(|| first.map(ModelInfo::id)) {
        effective
            .entry(ModelRole::Default)
            .or_insert_with(|| default.clone());
    }
    if let Some((recorded, _)) = models
        && (effective.len() != recorded.len()
            || recorded
                .iter()
                .any(|(role, info)| effective.get(role) != Some(info.id())))
    {
        return Err(make_recorder_error(
            "recorded role assignments disagree with the startup configuration",
        ));
    }
    if setup.selected_model.as_ref().is_some_and(|id| {
        Some(id) != selected.as_ref() && Some(id) != effective.get(&ModelRole::Default)
    }) || setup
        .role_models
        .iter()
        .any(|(role, id)| effective.get(role) != Some(id))
    {
        return Err(make_recorder_error(
            "model or role override conflicts with the recorded run",
        ));
    }
    setup.selected_model = selected;
    setup.role_models = roles;
    setup.limits.max_tool_iterations = saved.limits.max_tool_iterations;
    setup.limits.tool_iterations_ceiling = saved.limits.tool_iterations_ceiling;
    setup.limits.max_concurrency = saved.limits.max_concurrency;
    setup.limits.max_idle_tasks = saved.limits.max_idle_tasks;
    setup.limits.lua_memory_bytes = saved.limits.lua_memory_bytes;
    setup.max_tool_calls_in_flight = saved.max_tool_calls_in_flight;
    setup.has_user = saved.has_user;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use runvil::harness::{
        FindTextPrompt, HostResources, MemoryRecorder, OfflineBroker, PromptSet, Record, Timer,
    };
    use runvil::model::ModelCatalog;
    use runvil::packs::PackId;
    use runvil::plugin::{Pack, PackInfo, ToolContext};
    use runvil::vfs::{VfsError, VfsOp, VfsOutcome};
    use runvil::{BoxFuture, Harness, Host, RunSeed, ToolId, ToolInfo, ToolOutput};

    use super::*;
    use crate::{ForkPoint, Journal, Launch};

    struct Clock;

    impl Timer for Clock {
        fn sleep(&self, _: Duration) -> BoxFuture<'static, ()> {
            unreachable!()
        }
    }

    fn setup() -> RunSetup {
        RunSetup::new(
            Arc::new(MemoryRecorder::new()),
            Arc::new(OfflineBroker),
            Arc::new(Clock),
        )
    }

    const FILES: &str = r"---
name: files
description: Check tool files across a cut
runvil: 0
uses: [test/files]
---

## Save

```lua
tools.call('files/check', { save = true })
store.write('saved', 'Lua')
```

## Read

```lua
return tools.call('files/check', { save = false }) .. ':' .. store.read('saved')
```
";

    struct Files(ToolInfo);

    impl Pack for Files {
        fn tools(&self) -> Vec<ToolInfo> {
            vec![self.0.clone()]
        }

        fn call<'a>(
            &'a self,
            cx: ToolContext<'a>,
            args: Value,
        ) -> BoxFuture<'a, Result<ToolOutput, Error>> {
            Box::pin(async move {
                let files = cx.files();
                if args["save"] == true {
                    for op in [
                        VfsOp::Mkdir {
                            path: "/empty".into(),
                            recursive: false,
                        },
                        VfsOp::Write {
                            path: "/tmp".into(),
                            contents: vec![0, 254],
                        },
                        VfsOp::Append {
                            path: "/tmp".into(),
                            contents: vec![255, 0],
                        },
                        VfsOp::Rename {
                            from: "/tmp".into(),
                            to: "/saved".into(),
                        },
                    ] {
                        files.request(op).await.unwrap();
                    }
                    let refused = VfsOp::Write {
                        path: "/empty".into(),
                        contents: vec![1],
                    };
                    assert!(matches!(
                        files.request(refused).await,
                        Err(VfsError::IsADirectory { .. })
                    ));
                    return Ok(ToolOutput::trusted("saved"));
                }
                let list = VfsOp::List {
                    path: "/empty".into(),
                };
                assert_eq!(
                    files.request(list).await.unwrap(),
                    VfsOutcome::Entries(vec![])
                );
                let read = VfsOp::ReadRange {
                    path: "/saved".into(),
                    offset: 0,
                    len: 32,
                };
                let VfsOutcome::Bytes(bytes) = files.request(read).await.unwrap() else {
                    unreachable!()
                };
                Ok(ToolOutput::trusted(format!("{bytes:?}")))
            })
        }
    }

    async fn drive_files(session: &Session, vfs: Option<VfsRef>) -> (RunId, String) {
        let host = Host::builder(FindTextPrompt::new("files", FILES))
            .with_rust_plugin(|registry| {
                registry.insert(PackInfo::new("test/files"), |id: &PackId| {
                    let info = ToolId::parse(&format!("{id}/check"))?
                        .into_tool_info(
                            "Check files",
                            json!({"type":"object","properties":{"save":{"type":"boolean"}}}),
                        )
                        .with_changes_files(true);
                    Ok(Arc::new(Files(info)) as Arc<dyn Pack>)
                })
            })
            .build();
        let prompt = host.parse("files").unwrap();
        let mut options = session
            .setup(Arc::new(OfflineBroker), Arc::new(Clock))
            .unwrap();
        if let Some(vfs) = vfs {
            options.vfs = vfs;
        }
        let report = Harness::new(host, prompt, options).run().await.unwrap();
        (report.run_id, report.result.unwrap())
    }

    #[tokio::test]
    async fn live_tool_reads_restored_default_files_or_the_current_mount() {
        let journal = Journal::open(Path::new(":memory:")).await.unwrap();
        let parent = journal.start(Launch {
            prompt: "files".into(),
            args: "{}".into(),
            model: None,
        });
        let (run, result) = drive_files(&parent, None).await;
        assert_eq!(result, "[0, 254, 255, 0]:Lua");
        let cut = ForkPoint::AfterSection {
            section: "Save".into(),
            task_id: None,
            occurrence: 1,
        };
        let private = journal.fork(run, cut.clone(), None).await.unwrap();
        let (child, continued) = drive_files(&private, None).await;
        assert_eq!(continued, result);
        assert_eq!(
            journal.manifest(child).await.unwrap().unwrap()["config"]["vfs"],
            "memory"
        );

        let current = VfsRef::default();
        let access = current.acquire(Origin::new("set up workdir")).unwrap();
        access.mkdir("/empty", false).unwrap();
        access.write("/saved", &[42]).unwrap();
        access.close().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&count);
        let mount = VfsRef::builder()
            .mount("/", current.clone())
            .on_op(move |_| {
                observed.fetch_add(1, Ordering::SeqCst);
            })
            .build();
        let mounted = journal.fork(run, cut.clone(), None).await.unwrap();
        mounted
            .set_metadata(json!({"policy": {"vfs": "workdir"}}))
            .unwrap();
        let (external, output) = drive_files(&mounted, Some(mount)).await;
        assert_eq!(output, "[42]:Lua");
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert_eq!(
            journal.manifest(external).await.unwrap().unwrap()["config"]["vfs"],
            "external"
        );

        // A previously filled default retains its contents even when its
        // caller drops every other handle before starting the Harness.
        let filled = journal.fork(run, cut, None).await.unwrap();
        assert_eq!(drive_files(&filled, Some(current)).await.1, output);
    }

    #[test]
    fn private_mutations_follow_receipt_order_and_require_complete_success() {
        let append = |seq: u32| Stored {
            record: Record {
                kind: RecordKind::Effect,
                task_id: "0".into(),
                task_seq: seq,
                effect_id: Some(u64::from(seq)),
                payload: json!({"Vfs": {"call": 0, "op": {"Append": {
                    "path": "/file", "contents": seq.to_string()
                }}}}),
            },
            answer: None,
        };
        let answer = |seq, observed: Result<VfsOutcome, VfsError>| {
            let mut row = append(seq);
            let receipt = EffectAnswer::VfsReceipt(
                observed.as_ref().map(VfsReceipt::of).map_err(Clone::clone),
            );
            row.record.kind = RecordKind::Answer;
            row.record.payload = receipt.record();
            row.answer = history_codec::answer(&receipt, Some(&observed)).unwrap();
            row
        };
        let mut rows = vec![
            append(1),
            append(2),
            answer(2, Ok(VfsOutcome::Unit)),
            answer(1, Ok(VfsOutcome::Unit)),
            append(3),
            answer(
                3,
                Err(VfsError::Backend {
                    message: "refused".into(),
                }),
            ),
        ];
        let files = rebuild_memory(&rows).unwrap();
        assert_eq!(
            files
                .acquire(Origin::new("check"))
                .unwrap()
                .read("/file")
                .unwrap(),
            b"21"
        );
        // A fork can move from a workdir to private memory. Its own replay
        // must start with the new volume, not import the workdir's appends.
        let mut fresh = setup();
        let mut child = json!({"config": {}});
        let external = json!({"config": {"vfs": "external"}});
        prepare_files(&mut fresh, &rows, &external, &mut child["config"]).unwrap();
        assert!(fresh.vfs.is_fresh_default());
        assert_eq!(child["config"]["vfs_from"], rows.len());
        let mut mixed = rows.clone();
        mixed.extend([append(4), answer(4, Ok(VfsOutcome::Unit))]);
        let mut replay = setup();
        prepare_files(&mut replay, &mixed, &child, &mut json!({})).unwrap();
        let access = replay.vfs.acquire(Origin::new("check suffix")).unwrap();
        assert_eq!(access.read("/file").unwrap(), b"4");

        assert!(rebuild_memory(&rows[..5]).is_err());
        rows[5] = answer(3, Ok(VfsOutcome::Bytes(vec![3])));
        assert!(rebuild_memory(&rows).is_err());
        rows[5] = answer(3, Ok(VfsOutcome::Unit));
        rows[5].answer = None;
        assert!(rebuild_memory(&rows).is_err());
    }

    #[test]
    fn restores_limits_and_checks_roles_against_the_ordered_catalog() {
        let model = |server| ModelInfo::new(ModelId::new(server, "same").unwrap(), "", None, None);
        let first = model("a");
        let other = model("b");
        let models = (
            BTreeMap::from([
                (ModelRole::Default, first.clone()),
                (ModelRole::Strong, other.clone()),
            ]),
            ModelCatalog::new([first.clone(), other.clone()]).unwrap(),
        );
        let mut original = setup()
            .has_user(true)
            .max_tool_calls_in_flight(NonZeroUsize::MIN)
            .role_models(BTreeMap::from([(ModelRole::Strong, other.id.clone())]));
        original.limits.max_concurrency = NonZeroUsize::MIN;
        original.limits.tool_iterations_ceiling = NonZeroU32::MIN;
        let mut saved = config(&original);
        let mut restored = setup().selected_model(first.id.clone());
        restore_config(&mut restored, &saved, Some(&models)).unwrap();
        assert_eq!(config(&restored), saved);

        let mut conflicting = setup().selected_model(other.id);
        assert!(restore_config(&mut conflicting, &saved, Some(&models)).is_err());
        let mut wrong_role = setup().role_models(BTreeMap::from([(ModelRole::Strong, first.id)]));
        assert!(restore_config(&mut wrong_role, &saved, Some(&models)).is_err());
        let reordered = (
            models.0.clone(),
            ModelCatalog::new([model("b"), model("a")]).unwrap(),
        );
        assert!(restore_config(&mut setup(), &saved, Some(&reordered)).is_err());
        saved["limits"]["lua_memory_bytes"] = json!(0);
        assert!(restore_config(&mut setup(), &saved, Some(&models)).is_err());
    }

    const ENTRY: &str = "\u{feff}---\r\nname: main\r\ndescription: Main\r\nrunvil: 0\r\nprompts: [leaf]\r\n---\r\n\r\n## Only\r\n\r\nDone.  \r\n";
    const LEAF: &str = "---\nname: leaf\ndescription: Leaf\nrunvil: 0\nprompts: [Entry]\n---\n\n## Only\n\nCafé\t ";

    fn program(leaf: &str) -> (Arc<Host>, Arc<Prompt>) {
        let mut finder = PromptSet::new();
        finder.insert("Entry", ENTRY);
        finder.insert("leaf", leaf);
        let host = Host::builder(Arc::new(finder)).build();
        let prompt = host.parse("Entry").unwrap();
        (host, prompt)
    }

    #[tokio::test]
    async fn resume_checks_the_entire_graph_and_the_prepared_packs_before_progress() {
        let journal = Journal::open(Path::new(":memory:")).await.unwrap();
        let launch = Launch {
            prompt: "display.md".to_owned(),
            args: "{}".to_owned(),
            model: None,
        };
        let session = journal.start(launch.clone());
        let (host, prompt) = program(LEAF);
        let control = Harness::new(Arc::clone(&host), Arc::clone(&prompt), setup()).control();
        let shared = &session.shared;
        assert_eq!(
            shared
                .start_program(control, &prompt, &mut setup())
                .unwrap(),
            None
        );
        let initial = shared.startup_manifest().clone();
        assert_eq!(initial["ready"], false);
        let start = Timestamp::from_unix_millis(42);
        let seed = RunSeed::from_bytes([7; 32]);
        let id = shared
            .db
            .lock()
            .await
            .begin_archive(&launch, seed, start, None, 0, &initial)
            .unwrap();
        let run = RunId::from_raw(id);
        shared.begin(run).unwrap();
        let empty = (BTreeMap::new(), ModelCatalog::empty());
        let packs = json!({"plugins": [], "preludes": [], "tools": [], "roster": []});
        shared
            .prepare_program(run, &empty, packs.clone())
            .await
            .unwrap();
        let prepared = journal.manifest(run).await.unwrap().unwrap();
        assert_eq!(prepared["ready"], true);

        let resume = journal.resume(run).await.unwrap();
        let (edited_host, edited) = program(&format!("{LEAF}\n"));
        let control = Harness::new(edited_host, Arc::clone(&edited), setup()).control();
        assert!(
            resume
                .shared
                .start_program(control, &edited, &mut setup())
                .is_err()
        );

        let resume = journal.resume(run).await.unwrap();
        let mut options = resume
            .setup(Arc::new(OfflineBroker), Arc::new(Clock))
            .unwrap();
        let control = Harness::new(host, Arc::clone(&prompt), setup()).control();
        let restored = resume
            .shared
            .start_program(control, &prompt, &mut options)
            .unwrap();
        assert_eq!(restored, Some(start));
        assert_eq!(options.seed, Some(seed));
        resume.shared.begin(run).unwrap();
        let mut changed = packs;
        changed["tools"] = json!([{"name":"extra"}]);
        assert!(
            resume
                .shared
                .prepare_program(run, &empty, changed)
                .await
                .is_err()
        );
        assert!(!resume.shared.progress.borrow().armed);
        assert_eq!(journal.manifest(run).await.unwrap().unwrap(), prepared);
    }

    #[tokio::test]
    async fn edited_forks_capture_their_own_sources_and_zero_cuts_can_reselect() {
        let journal = Journal::open(Path::new(":memory:")).await.unwrap();
        let launch = Launch {
            prompt: "display.md".to_owned(),
            args: "{}".to_owned(),
            model: None,
        };
        let session = journal.start(launch);
        let metadata = json!({"version": 9, "entry": "display.md"});
        session.set_metadata(metadata.clone()).unwrap();
        let mut resources = HostResources::new();
        resources
            .provide("vendor/private", || unreachable!())
            .unwrap();
        let setup = session
            .setup(Arc::new(OfflineBroker), Arc::new(Clock))
            .unwrap()
            .resources(resources);
        let (host, prompt) = program(LEAF);
        let report = Harness::new(host, prompt, setup).run().await.unwrap();
        report.result.unwrap();
        let run = report.run_id;
        let raw = journal.manifest(run).await.unwrap().unwrap();
        assert_eq!(raw["version"], 1);
        assert_eq!(raw["entry"], "Entry");
        assert_eq!(raw["sources"], json!({"Entry": ENTRY, "leaf": LEAF}));
        assert_eq!(raw["agent"], metadata);
        assert_eq!(raw["ready"], true);
        assert!(matches!(
            session.set_metadata(Value::Null),
            Err(JournalError::Begun)
        ));

        let edited = format!("{LEAF}\n");
        let (host, prompt) = program(&edited);
        let zero = journal.fork(run, ForkPoint::Record(0), None).await.unwrap();
        assert_eq!(zero.replayed_prefix_len(), 0);
        assert!(zero.recorded_models().unwrap().is_none());
        let child = journal
            .fork(run, ForkPoint::PauseOrEnd, None)
            .await
            .unwrap();
        assert!(child.replayed_prefix_len() > 0);
        assert_eq!(
            child.recorded_models().unwrap(),
            Some((BTreeMap::new(), ModelCatalog::empty()))
        );
        let options = child
            .setup(Arc::new(OfflineBroker), Arc::new(Clock))
            .unwrap();
        let replay = Harness::new(host, prompt, options).run().await.unwrap();
        replay.result.unwrap();
        let copy = journal.manifest(replay.run_id).await.unwrap().unwrap();
        assert_eq!(copy["sources"]["leaf"], edited);
        assert_eq!(copy["copy_pending"], false);
        assert_eq!(copy["actual_cutoff"], child.replayed_prefix_len());
        assert_eq!(journal.manifest(run).await.unwrap().unwrap(), raw);
    }
}
