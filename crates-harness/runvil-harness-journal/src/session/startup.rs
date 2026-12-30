//! Capture the parsed program before the recorder opens a row. The Harness
//! supplies the prepared Packs before the first step.
//! For a private memory volume, rebuild successful tool changes in isolation.
//! The driver still supplies the recorded file receipts during replay.
//! `config.vfs` identifies run-private memory (`memory`) or caller-owned files
//! (`external`). `vfs_from`, when present, is the first record of the private
//! volume after a change of backend.

use std::collections::HashMap;
use std::iter;
use std::num::{NonZeroU32, NonZeroUsize};
use std::sync::{MutexGuard, PoisonError};

use runvil_harness::effect::{EffectAnswer, VfsReceipt};
use runvil_harness::harness::{RecordKind, RunId, make_recorder_error};
use runvil_harness::vfs::{Origin, VfsOp, VfsRef};
use runvil_harness::{Prompt, RunControl, RunSetup};
use runvil_types::{Error, Timestamp};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Session, Shared};
use crate::db::Stored;
use crate::error::JournalError;
use crate::history_codec;
use crate::journal::valid_prepared_setup;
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

    /// Whether this session has a prepared setup for replay. A resume can
    /// be ready even before the first record. A fresh run, a fork at zero
    /// or a resume interrupted before Pack preparation starts unprepared.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] for an invalid setup or when records or stop notes
    /// require a missing setup.
    pub fn replay_ready(&self) -> Result<bool, Error> {
        Ok(self.shared.prepared_manifest()?.is_some())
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

    fn restores_config(&self) -> bool {
        // A resume can have saved settings even before its first record.
        // A fork at record zero starts with fresh choices.
        (self.snapshot.is_some() && !self.is_fork()) || self.has_prefix()
    }

    pub(super) fn start_program(
        &self,
        control: RunControl,
        prompt: &Prompt,
        setup: &mut RunSetup,
    ) -> Result<Option<Timestamp>, Error> {
        let mut state = self.state();
        if state.control.is_some() || state.begun || self.diverged() {
            return Err(make_recorder_error(JournalError::Begun));
        }
        state.control = Some(control);
        // A refusal here precedes begin_run, so the recorder cannot settle
        // waiters on our behalf.
        self.capture_program(prompt, setup, &state.old)
            .inspect_err(|_| self.fail_replay(&mut state))?;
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
        let mut raw = self.startup_manifest();
        let prepared = if self.restores_config() {
            let ready = previous_ready(&raw, self.has_prefix())?;
            if !fork && (raw["entry"] != prompt.file() || raw["sources"] != sources) {
                return Err(make_recorder_error(
                    "resume requires the recorded prompt graph; fork to edit a prompt",
                ));
            }
            restore_config(setup, &raw["config"])?;
            ready
        } else {
            false
        };

        // A fork needs the parent's expected Packs for validation,
        // but becomes ready only after its own Packs pass preparation.
        let mut next = json!({
            "version": 1,
            "entry": prompt.file(),
            "ready": prepared && !fork,
            "config": config(setup),
            "agent": null,
            "packs": null,
        });
        next["sources"] = sources;
        prepare_files(setup, prefix, &raw, &mut next["config"])?;
        // Keep the child's cutoffs, but never inherit the parent's terminal snapshot.
        for key in ["agent", "requested_cutoff", "actual_cutoff", "cancel"] {
            if let Some(value) = raw.get_mut(key) {
                next[key] = value.take();
            }
        }
        if prepared {
            next["packs"] = raw["packs"].take();
        }
        *raw = next;
        Ok(())
    }

    fn prepared_manifest(&self) -> Result<Option<MutexGuard<'_, Value>>, Error> {
        let started = self.state().control.is_some();
        if !started && !self.restores_config() {
            return Ok(None);
        }
        let raw = self.startup_manifest();
        // capture_program validated the parent's Packs before clearing ready
        // for the child's own preparation.
        if started && self.is_fork() && self.has_prefix() {
            return Ok(Some(raw));
        }
        Ok(previous_ready(&raw, self.has_prefix())?.then_some(raw))
    }

    pub(super) fn saved_packs(&self) -> Result<Option<Value>, Error> {
        Ok(self.prepared_manifest()?.map(|raw| raw["packs"].clone()))
    }

    pub(super) async fn prepare_program(&self, run: RunId, packs: Value) -> Result<(), Error> {
        let mut raw = self.startup_manifest().clone();
        if (raw["ready"] == true || self.has_prefix()) && raw["packs"] != packs {
            self.fail_replay(&mut self.state());
            return Err(make_recorder_error(
                "prepared Plugins or Packs differ from the recorded run",
            ));
        }
        raw["packs"] = packs;
        raw["ready"] = Value::Bool(true);
        // On in-place resume, a failed comparison must leave the original
        // file ownership and reconstruction offset available to the next try.
        if self.is_fork() || !self.has_prefix() {
            self.db
                .lock()
                .await
                .set_manifest(run.get(), &raw)
                .inspect_err(|_| self.fail_replay(&mut self.state()))
                .map_err(make_recorder_error)?;
        }
        *self.startup_manifest() = raw;
        self.arm_stall();
        Ok(())
    }

    /// The serial recorder drives both records and stops. It must commit the
    /// last match itself, even when the run never dispatches live work.
    pub(crate) async fn publish_if_matched(&self, run: RunId) -> Result<(), String> {
        if !self.progress.borrow().matched() {
            return Ok(());
        }
        let mut db = self.db.lock().await;
        let result = if self.is_fork() {
            db.publish_fork(run.get(), self.replayed_prefix_len())
        } else {
            db.set_manifest(run.get(), &self.startup_manifest())
        };
        drop(db);
        if let Err(error) = result {
            let reason = format!("could not publish replay of run {}: {error}", run.get());
            let mut state = self.state();
            state.divergence = Some(reason.clone());
            self.fail_replay(&mut state);
            return Err(reason);
        }
        self.completion.send_replace(Some(true));
        Ok(())
    }
}

fn prepare_files(
    setup: &mut RunSetup,
    prefix: &[Stored],
    saved: &Value,
    config: &mut Value,
) -> Result<(), Error> {
    // An explicitly supplied handle or a live workdir proxy belongs to the
    // caller. Never probe it or use it to apply historical changes.
    let Some(files) = setup.private_memory() else {
        config["vfs"] = Value::from("external");
        return Ok(());
    };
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
        rebuild_memory(files, &prefix[first..])?;
    }
    Ok(())
}

fn rebuild_memory(files: &VfsRef, records: &[Stored]) -> Result<(), Error> {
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
        let op = VfsOp::deserialize(op).map_err(|_| invalid())?;
        access.perform(&op).map_err(|error| {
            make_recorder_error(format!("cannot rebuild private files: {}", error.tag()))
        })?;
    }
    if !pending.is_empty() {
        return Err(invalid());
    }
    access.close().map_err(make_recorder_error)?;
    Ok(())
}

fn incomplete() -> Error {
    make_recorder_error("incomplete or incompatible journal startup manifest")
}

fn previous_ready(raw: &Value, required: bool) -> Result<bool, Error> {
    if raw["version"] != 1 {
        return Err(incomplete());
    }
    match raw["ready"].as_bool() {
        Some(true) if valid_prepared_setup(raw) => {
            if let Some(binding) = raw["packs"]["roster"]
                .as_array()
                .and_then(|roster| roster.iter().find(|binding| binding["kind"] == "rust"))
            {
                return Err(make_recorder_error(format!(
                    "incompatible historical Rust Pack binding for {}; inspect the archive or start a new run",
                    binding["fqn"]
                )));
            }
            Ok(true)
        }
        Some(false) if !required => Ok(false),
        _ => Err(incomplete()),
    }
}

fn config(setup: &RunSetup) -> Value {
    let limits = setup.limits;
    json!({
        "journal_version": env!("CARGO_PKG_VERSION"),
        "limits": {
            "max_tool_iterations": limits.max_tool_iterations,
            "tool_iterations_ceiling": limits.tool_iterations_ceiling,
            "max_concurrency": limits.max_concurrency,
            "max_idle_tasks": limits.max_idle_tasks,
            "lua_memory_bytes": limits.lua_memory_bytes,
        },
        "max_tool_calls_in_flight": setup.max_tool_calls_in_flight,
        "has_user": setup.has_user,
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
}

fn restore_config(setup: &mut RunSetup, config: &Value) -> Result<(), Error> {
    let saved = Settings::deserialize(config).map_err(|_| incomplete())?;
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
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Waker};
    use std::time::Duration;

    use runvil_context::OfflineBroker;
    use runvil_harness::harness::{
        FindTextPrompt, HostResources, MemoryRecorder, PromptSet, Record, RunMeta, RunRecorder,
        StopAt, StopCheck, Timer,
    };
    use runvil_harness::vfs::{VfsError, VfsOutcome};
    use runvil_harness::{Harness, Host, RunSeed};
    use runvil_plugin_sdk as sdk;
    use runvil_types::{BoxFuture, ModelId, ModelRole};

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

    struct Files;

    impl sdk::Plugin for Files {
        const NAME: &'static str = "files";
        const VERSION: &'static str = "1";
        const PACKS: &'static [sdk::PackInfo] = &[sdk::PackInfo::new("test/files")];

        fn load(_: &str) -> Result<Self, sdk::Refusal> {
            Ok(Self)
        }

        fn new_pack(&self, _: &str, _: &str) -> Result<Box<dyn sdk::Pack>, sdk::Refusal> {
            Ok(Box::new(Self))
        }
    }

    impl sdk::Pack for Files {
        fn tools(&self) -> Vec<sdk::ToolInfo> {
            vec![
                sdk::ToolInfo::new(
                    "check",
                    "Check files",
                    json!({"type":"object","properties":{"save":{"type":"boolean"}}}),
                )
                .with_changes_files(true),
            ]
        }

        fn call<'a>(
            &'a self,
            files: sdk::ToolCall<'a>,
        ) -> BoxFuture<'a, Result<sdk::ToolOutput, sdk::ToolError>> {
            Box::pin(async move {
                let args: Value = serde_json::from_str(files.arguments()).unwrap();
                if args["save"] == true {
                    files.mkdir("/empty", false).await.unwrap();
                    files.write("/tmp", [0, 254]).await.unwrap();
                    files.append("/tmp", [255, 0]).await.unwrap();
                    files.rename("/tmp", "/saved").await.unwrap();
                    assert_eq!(
                        files.write("/empty", [1]).await.unwrap_err().kind(),
                        sdk::FileErrorKind::IsADirectory
                    );
                    return Ok(sdk::ToolOutput::trusted("saved"));
                }
                assert!(files.list("/empty").await.unwrap().is_empty());
                let bytes = files.read_range("/saved", 0, 32).await.unwrap();
                Ok(sdk::ToolOutput::trusted(format!("{bytes:?}")))
            })
        }
    }

    async fn drive_files(session: &Session, vfs: Option<VfsRef>) -> (RunId, String) {
        let host = Host::builder(FindTextPrompt::new("files", FILES))
            .with_plugin(sdk::entry::<Files>)
            .build();
        let prompt = host.parse("files").unwrap();
        let mut options = session.setup(Arc::new(OfflineBroker), Arc::new(Clock));
        if let Some(vfs) = vfs {
            options = options.vfs(vfs);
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
        private
            .set_metadata(json!({"policy": {"vfs": "workdir"}}))
            .unwrap();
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
        let files = VfsRef::default();
        rebuild_memory(&files, &rows).unwrap();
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
        assert!(fresh.private_memory().is_some());
        assert_eq!(child["config"]["vfs_from"], rows.len());
        // An explicitly supplied empty default still counts as caller-owned
        // even when it is the sole handle.
        let mut explicit = setup().vfs(VfsRef::default());
        let mut explicit_cfg = json!({});
        let memory = json!({"config": {"vfs": "memory"}});
        prepare_files(&mut explicit, &rows, &memory, &mut explicit_cfg).unwrap();
        assert_eq!(explicit_cfg["vfs"], "external");
        assert!(explicit.private_memory().is_none());
        let retained = VfsRef::default();
        let mut cloned = setup().vfs(retained.clone());
        prepare_files(&mut cloned, &rows, &memory, &mut explicit_cfg).unwrap();
        assert_eq!(
            cloned.file_source(),
            runvil_harness::FileSource::CallerManaged
        );
        assert!(
            !retained
                .acquire(Origin::new("inspect clone"))
                .unwrap()
                .exists("/file")
                .unwrap()
        );
        let mut mixed = rows.clone();
        mixed.extend([append(4), answer(4, Ok(VfsOutcome::Unit))]);
        let mut replay = setup();
        prepare_files(&mut replay, &mixed, &child, &mut json!({})).unwrap();
        let access = replay
            .private_memory()
            .expect("memory suffix is restored")
            .acquire(Origin::new("check suffix"))
            .unwrap();
        assert_eq!(access.read("/file").unwrap(), b"4");

        assert!(rebuild_memory(&VfsRef::default(), &rows[..5]).is_err());
        rows[5] = answer(3, Ok(VfsOutcome::Bytes(vec![3])));
        assert!(rebuild_memory(&VfsRef::default(), &rows).is_err());
        rows[5] = answer(3, Ok(VfsOutcome::Unit));
        rows[5].answer = None;
        assert!(rebuild_memory(&VfsRef::default(), &rows).is_err());
    }

    #[test]
    fn restores_limits_and_user_access_but_keeps_current_model_choices() {
        let old = ModelId::new("old", "shared").unwrap();
        let mut original = setup()
            .has_user(true)
            .max_tool_calls_in_flight(NonZeroUsize::MIN)
            .selected_model(old.clone())
            .role_models(BTreeMap::from([(ModelRole::Strong, old)]));
        original.limits.max_concurrency = NonZeroUsize::MIN;
        original.limits.tool_iterations_ceiling = NonZeroU32::MIN;
        let saved = config(&original);
        assert!(saved.get("selected_model").is_none());
        assert!(saved.get("role_models").is_none());

        let mut legacy = saved.clone();
        legacy["selected_model"] = json!({"server": "old", "name": "shared"});
        legacy["role_models"] = json!({"strong": {"server": "old", "name": ""}});
        let current = ModelId::new("current", "shared").unwrap();
        let roles = BTreeMap::from([(ModelRole::Strong, current.clone())]);
        let mut restored = setup().selected_model(current.clone()).role_models(roles);
        restore_config(&mut restored, &legacy).unwrap();
        assert_eq!(config(&restored), saved);
        assert_eq!(restored.selected_model, Some(current));
        assert_eq!(
            restored.file_source(),
            runvil_harness::FileSource::PrivateMemory
        );

        legacy["limits"]["lua_memory_bytes"] = json!(0);
        assert!(restore_config(&mut setup(), &legacy).is_err());
    }

    const ENTRY: &str = "\u{feff}---\r\nname: main\r\ndescription: Main\r\nrunvil: 0\r\nprompts: [leaf]\r\n---\r\n\r\n## Only\r\n\r\nDone.  \r\n";
    const LEAF: &str = "---\nname: leaf\ndescription: Leaf\nrunvil: 0\nprompts: [Entry]\n---\n\n## Only\n\nCafÃ©\t ";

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
        assert!(!session.replay_ready().unwrap());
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
        assert!(initial.get("models").is_none());
        let start = Timestamp::from_unix_millis(42);
        let seed = RunSeed::from_bytes([7; 32]);
        let id = shared
            .db
            .lock()
            .await
            .begin_archive(&launch, seed, start, None, &initial)
            .unwrap();
        let run = RunId::from_raw(id);
        shared.begin(run).unwrap();
        let interrupted = journal.resume(run).await.unwrap();
        assert!(!interrupted.replay_ready().unwrap());
        assert!(interrupted.shared.saved_packs().unwrap().is_none());
        let packs = json!({"plugins": [], "preludes": [], "tools": [], "roster": []});
        shared.prepare_program(run, packs.clone()).await.unwrap();
        let mut prepared = journal.manifest(run).await.unwrap().unwrap();
        assert_eq!(prepared["ready"], true);
        assert!(prepared.get("models").is_none());
        prepared["models"] = json!({"catalog": "obsolete"});
        prepared["config"]["role_models"] = json!(false);
        prepared["config"]["selected_model"] = json!({"name": ""});
        shared.db.lock().await.set_manifest(id, &prepared).unwrap();

        let resume = journal.resume(run).await.unwrap();
        assert!(resume.replay_ready().unwrap());
        assert_eq!(resume.shared.saved_packs().unwrap().as_ref(), Some(&packs));
        let (edited_host, edited) = program(&format!("{LEAF}\n"));
        let control = Harness::new(edited_host, Arc::clone(&edited), setup()).control();
        assert!(
            resume
                .shared
                .start_program(control, &edited, &mut setup())
                .is_err()
        );

        let resume = journal.resume(run).await.unwrap();
        let mut options = resume.setup(Arc::new(OfflineBroker), Arc::new(Clock));
        let control = Harness::new(host, Arc::clone(&prompt), setup()).control();
        let restored = resume
            .shared
            .start_program(control, &prompt, &mut options)
            .unwrap();
        assert_eq!(restored, Some(start));
        assert_eq!(options.seed, Some(seed));
        let captured = resume.shared.startup_manifest().clone();
        assert!(captured.get("models").is_none());
        assert!(captured["config"].get("role_models").is_none());
        assert!(captured["config"].get("selected_model").is_none());
        resume.shared.begin(run).unwrap();
        let mut changed = packs;
        changed["tools"] = json!([{"name":"extra"}]);
        assert!(resume.shared.prepare_program(run, changed).await.is_err());
        assert!(!resume.shared.progress.borrow().armed);
        assert_eq!(journal.manifest(run).await.unwrap().unwrap(), prepared);
    }

    #[tokio::test]
    async fn resume_commits_file_ownership_only_after_the_terminal_stop_matches() {
        let journal = Journal::open(Path::new(":memory:")).await.unwrap();
        let first = journal.start(Launch {
            prompt: "Entry".to_owned(),
            args: "{}".to_owned(),
            model: None,
        });
        let (host, prompt) = program(LEAF);
        let start = |session: &Session, mut options: RunSetup| {
            let control = Harness::new(Arc::clone(&host), Arc::clone(&prompt), setup()).control();
            session
                .shared
                .start_program(control, &prompt, &mut options)
                .unwrap();
            session.test_recorder()
        };
        let meta = || RunMeta {
            started_at: Timestamp::UNIX_EPOCH,
            seed: RunSeed::from_bytes([7; 32]),
        };
        let packs = json!({"plugins": [], "preludes": [], "tools": [], "roster": []});
        let record = Record {
            kind: RecordKind::Event,
            task_id: "0".into(),
            task_seq: 1,
            effect_id: None,
            payload: json!({"kind":"section_started","section":"Only"}),
        };
        let stop = StopAt {
            after: 1,
            check: 1,
            at: StopCheck::BeforeStep,
            reached: 0,
        };
        let writer = start(&first, setup());
        let run = writer.begin_run(meta()).await.unwrap();
        first
            .shared
            .prepare_program(run, packs.clone())
            .await
            .unwrap();
        writer.append(run, record.clone()).await.unwrap();
        writer.record_stop(run, stop).await.unwrap();
        drop(writer);
        let saved = journal.manifest(run).await.unwrap().unwrap();
        assert_eq!(saved["config"]["vfs"], "memory");

        let failed = journal.resume(run).await.unwrap();
        let writer = start(&failed, setup().vfs(VfsRef::default()));
        writer.begin_run(meta()).await.unwrap();
        failed
            .shared
            .prepare_program(run, packs.clone())
            .await
            .unwrap();
        writer.append(run, record.clone()).await.unwrap();
        assert!(
            writer
                .record_stop(run, StopAt { check: 2, ..stop })
                .await
                .is_err()
        );
        assert!(!failed.replayed().await);
        assert_eq!(journal.manifest(run).await.unwrap().unwrap(), saved);

        let retry = journal.resume(run).await.unwrap();
        let writer = start(&retry, setup().vfs(VfsRef::default()));
        writer.begin_run(meta()).await.unwrap();
        retry.shared.prepare_program(run, packs).await.unwrap();
        writer.append(run, record).await.unwrap();
        assert!(retry.replaying());
        let held = retry.shared.db.lock().await;
        let mut last = writer.record_stop(run, stop);
        assert!(
            last.as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        assert!(retry.replaying());
        assert_eq!(held.manifest(run.get()).unwrap().unwrap(), saved);
        drop(held);
        last.await.unwrap();
        assert!(retry.replayed().await);
        assert_eq!(
            journal.manifest(run).await.unwrap().unwrap()["config"]["vfs"],
            "external"
        );
        writer.end_run(run, Ok("done".into())).await.unwrap();
    }

    #[tokio::test]
    async fn edited_forks_capture_their_own_sources_and_only_prefixes_reuse_packs() {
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
        let options = session
            .setup(Arc::new(OfflineBroker), Arc::new(Clock))
            .resources(resources);
        let (host, prompt) = program(LEAF);
        let report = Harness::new(host, prompt, options).run().await.unwrap();
        report.result.unwrap();
        let run = report.run_id;
        let raw = journal.manifest(run).await.unwrap().unwrap();
        assert_eq!(raw["version"], 1);
        assert_eq!(raw["entry"], "Entry");
        assert_eq!(raw["sources"], json!({"Entry": ENTRY, "leaf": LEAF}));
        assert_eq!(raw["agent"], metadata);
        assert!(raw["config"].get("streaming").is_none());
        assert_eq!(raw["ready"], true);
        assert!(matches!(
            session.set_metadata(Value::Null),
            Err(JournalError::Begun)
        ));

        let edited = format!("{LEAF}\n");
        let (host, prompt) = program(&edited);
        let zero = journal.fork(run, ForkPoint::Record(0), None).await.unwrap();
        assert_eq!(zero.replayed_prefix_len(), 0);
        assert!(!zero.replay_ready().unwrap());
        assert!(zero.shared.saved_packs().unwrap().is_none());
        let rejected = journal
            .fork(run, ForkPoint::PauseOrEnd, None)
            .await
            .unwrap();
        let control = Harness::new(Arc::clone(&host), Arc::clone(&prompt), setup()).control();
        let mut options = rejected.setup(Arc::new(OfflineBroker), Arc::new(Clock));
        rejected
            .shared
            .start_program(control, &prompt, &mut options)
            .unwrap();
        assert_eq!(
            rejected.shared.saved_packs().unwrap().unwrap(),
            raw["packs"]
        );
        let writer = rejected.test_recorder();
        let id = writer
            .begin_run(RunMeta {
                started_at: Timestamp::UNIX_EPOCH,
                seed: RunSeed::from_bytes([7; 32]),
            })
            .await
            .unwrap();
        let info = journal.run_info(id).await.unwrap();
        assert_eq!(info.parent_run_id, Some(run));
        assert_eq!(info.replayed_records, 0);
        let pending = journal.manifest(id).await.unwrap().unwrap();
        assert_eq!(pending["ready"], false);
        assert_eq!(pending["actual_cutoff"], rejected.replayed_prefix_len());
        assert!(
            rejected
                .shared
                .prepare_program(id, json!({}))
                .await
                .is_err()
        );
        assert!(!rejected.replayed().await);
        drop(writer);
        assert_eq!(journal.manifest(id).await.unwrap().unwrap()["ready"], false);
        let child = journal
            .fork(run, ForkPoint::PauseOrEnd, None)
            .await
            .unwrap();
        assert!(child.replayed_prefix_len() > 0);
        assert!(child.replay_ready().unwrap());
        assert_eq!(child.shared.saved_packs().unwrap().unwrap(), raw["packs"]);
        let options = child.setup(Arc::new(OfflineBroker), Arc::new(Clock));
        let replay = Harness::new(host, prompt, options).run().await.unwrap();
        replay.result.unwrap();
        let saved = journal.manifest(replay.run_id).await.unwrap().unwrap();
        assert_eq!(saved["sources"]["leaf"], edited);
        assert_eq!(saved["ready"], true);
        assert_eq!(saved["actual_cutoff"], child.replayed_prefix_len());
        assert_eq!(journal.manifest(run).await.unwrap().unwrap(), raw);
    }
}
