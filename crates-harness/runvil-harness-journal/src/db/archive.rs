//! Run-local setup and finalization. Source and output bytes stay out of
//! listings and are only loaded by callers requesting those attachments.

use std::collections::BTreeSet;

use runvil_journal::Attachment;
use serde_json::Map;

use super::{
    AbandonGuard, ArchiveBatch, ArchiveView, BackendError, Batch, Db, DbWriter, JournalError,
    Launch, Origin, Outcome, OutputLog, Position, RunSeed, Summary, Timestamp, Value, now_ms,
    storage_id,
};
use crate::inspect::{MaterializedFiles, Materializer};
use serde::{Deserialize, Serialize};

const SOURCES: &str = "sources";
const OUTPUTS: &str = "outputs";
const FINAL: &str = "final";

#[derive(Deserialize)]
struct Setup {
    fields: Map<String, Value>,
    source_count: usize,
}

#[derive(Serialize, Deserialize)]
struct Final {
    unread: Vec<String>,
    failure: Option<Value>,
    vfs_unavailable: BTreeSet<String>,
    file_count: usize,
}

fn validate_manifest(fields: &Map<String, Value>) -> Result<&Map<String, Value>, JournalError> {
    let invalid = || JournalError::Corrupt("invalid version 2 archive manifest".into());
    let entry = fields
        .get("entry")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let sources = fields
        .get("sources")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    if fields.get("version").and_then(Value::as_u64) != Some(2)
        || (fields.get("ready") == Some(&Value::Bool(true))
            && fields.get("models").and_then(Value::as_i64).is_none())
        || !fields.get("ready").is_some_and(Value::is_boolean)
        || !sources.contains_key(entry)
        || !sources.values().all(Value::is_string)
    {
        return Err(invalid());
    }
    Ok(sources)
}

fn metadata(manifest: &Value, source_count: usize) -> Result<ArchiveBatch, JournalError> {
    #[derive(Serialize)]
    struct Metadata<'a> {
        fields: &'a Map<String, Value>,
        source_count: usize,
    }
    let fields = manifest
        .as_object()
        .ok_or_else(|| JournalError::Corrupt("expected a manifest object".into()))?;
    if fields.contains_key("sources") {
        return Err(JournalError::Corrupt(
            "expected source-free metadata".into(),
        ));
    }
    let mut batch = ArchiveBatch::default();
    batch.changes.state = Some(serde_json::to_string(&Metadata {
        fields,
        source_count,
    })?);
    Ok(batch)
}

fn capture(manifest: &mut Value) -> Result<ArchiveBatch, JournalError> {
    let fields = manifest
        .as_object_mut()
        .ok_or_else(|| JournalError::Corrupt("expected a manifest object".into()))?;
    validate_manifest(fields)?;
    let Some(Value::Object(sources)) = fields.remove("sources") else {
        return Err(JournalError::Corrupt("expected a source graph".into()));
    };
    let mut batch = metadata(manifest, sources.len())?;
    for (name, text) in sources {
        let Value::String(text) = text else {
            return Err(JournalError::Corrupt("expected prompt source text".into()));
        };
        batch.attachments.push(Attachment {
            group: SOURCES.into(),
            name,
            bytes: text.into_bytes(),
        });
    }
    Ok(batch)
}

impl Db {
    #[cfg(test)]
    pub(crate) fn begin_archive(
        &self,
        launch: &Launch,
        seed: RunSeed,
        started_at: Timestamp,
        origin: Origin,
        manifest: &Value,
    ) -> Result<DbWriter, JournalError> {
        let root =
            matches!(origin, Origin::Root) || matches!(&origin,Origin::Fork(p) if p.end.0==0);
        let mut fields = manifest.clone();
        let mut writer = self
            .admit(launch, seed, started_at, origin, &mut fields)
            .map_err(|(_, err)| err)?;
        if root && fields["ready"] == true {
            fields["models"] = Value::Null;
            writer.ready(
                &mut fields,
                &runvil_types::ModelCatalog::empty(),
                &runvil_types::ModelSelection::default(),
            )?;
        }
        Ok(writer)
    }

    pub(crate) fn admit(
        &self,
        launch: &Launch,
        seed: RunSeed,
        started_at: Timestamp,
        origin: Origin,
        manifest: &mut Value,
    ) -> Result<DbWriter, (Option<i64>, JournalError)> {
        let backend = self.require_writer().map_err(|err| (None, err))?;
        let (parent, selected) = match &origin {
            Origin::Root => (None, None),
            Origin::Fork(prefix) => (Some(prefix.parent), Some(prefix.end)),
        };
        let summary = Summary {
            launch: launch.clone(),
            seed,
            logical_start: started_at.unix_millis(),
            wall_start: now_ms(),
            parent,
            outcome: None,
        };
        // Validate before admission. A crash between admission and setup
        // leaves a recognizable interrupted run, never a partial source graph.
        let setup = (!manifest.is_null())
            .then(|| capture(manifest))
            .transpose()
            .map_err(|err| (None, err))?;
        let encoded = serde_json::to_string(&summary).map_err(|err| (None, err.into()))?;
        let writer = backend
            .begin_archive(origin, &encoded)
            .map_err(|err| (None, err.into()))?;
        let mut active = DbWriter {
            ordinal: 0,
            #[cfg(test)]
            db: self.clone(),
            writer,
            end: Position(0),
            selected,
            summary,
            source_count: setup.as_ref().map_or(0, |batch| batch.attachments.len()),
            outputs: OutputLog::default(),
        };
        let id = active.id();
        if let Some(batch) = setup
            && let Err(err) = active.commit(&batch)
        {
            // Drop `active` first to release the archive writer lease before
            // returning the confirmed run ID for caller inspection or cleanup.
            drop(active);
            return Err((Some(id), err));
        }
        Ok(active)
    }

    pub(crate) fn abandon(
        &self,
        run: i64,
        guard: AbandonGuard,
        reason: &str,
    ) -> Result<(), JournalError> {
        let backend = self.require_writer()?;
        let id = storage_id(run)?;
        let mut summary: Summary = serde_json::from_str(&self.view(run)?.info().summary)?;
        summary.outcome = Some(Outcome {
            status: "failed".into(),
            result: reason.to_owned(),
            ended_at: now_ms(),
            paused_at_seq: None,
            abandoned: true,
        });
        // OnlyUnfinished is checked inside the backend's writer lease.
        match backend.abandon(id, guard, &serde_json::to_string(&summary)?) {
            Err(BackendError::Unfinished(_)) if guard == AbandonGuard::OnlyUnfinished => {
                let ids = self
                    .reader()
                    .unfinished_runs()?
                    .into_iter()
                    .filter(|info| !info.finished)
                    .map(|info| info.id.get())
                    .collect::<Vec<_>>();
                return Err(if ids.len() > 1 {
                    JournalError::Ambiguous(ids)
                } else {
                    JournalError::Changed(run)
                });
            }
            Err(BackendError::Ended(_)) if guard == AbandonGuard::OnlyUnfinished => {
                return Err(JournalError::Changed(run));
            }
            other => other?,
        }
        self.checkpoint().map(|_| ())
    }

    pub(crate) fn manifest(&self, run: i64) -> Result<Option<Value>, JournalError> {
        Self::read_manifest(self.view(run)?.as_ref())
    }

    pub(crate) fn outputs(&self, run: i64) -> Result<Option<MaterializedFiles>, JournalError> {
        Self::read_outputs(self.view(run)?.as_ref())
    }

    pub(super) fn read_setup(view: &dyn ArchiveView) -> Result<Option<Value>, JournalError> {
        let Some(state) = &view.head().state else {
            return Ok(None);
        };
        let Setup {
            mut fields,
            source_count,
        } = serde_json::from_str(state)?;
        let mut sources = Map::new();
        for file in view.attachments(SOURCES)? {
            let text = String::from_utf8(file.bytes).map_err(|_| {
                JournalError::Corrupt(format!("invalid prompt source {:?}", file.name))
            })?;
            sources.insert(file.name, Value::String(text));
        }
        if sources.len() != source_count || fields.contains_key("sources") {
            return Err(JournalError::Corrupt(format!(
                "inconsistent sources for run {}",
                view.head().id.get()
            )));
        }
        fields.insert("sources".into(), Value::Object(sources));
        validate_manifest(&fields)?;
        Ok(Some(Value::Object(fields)))
    }

    pub(super) fn read_manifest(view: &dyn ArchiveView) -> Result<Option<Value>, JournalError> {
        let Some(mut saved) = Self::read_setup(view)? else {
            return Ok(None);
        };
        if view.info().finished {
            let snapshot = if abandoned(view)? {
                let (_, unavailable) = materialize(view)?;
                Final {
                    unread: Vec::new(),
                    failure: None,
                    vfs_unavailable: unavailable,
                    file_count: 0,
                }
            } else {
                read_final(view)?
            };
            saved["unread"] = Value::from(snapshot.unread);
            saved["failure"] = snapshot.failure.unwrap_or(Value::Null);
            saved["vfs_unavailable"] = serde_json::to_value(snapshot.vfs_unavailable)?;
        }
        Ok(Some(saved))
    }

    pub(super) fn read_outputs(
        view: &dyn ArchiveView,
    ) -> Result<Option<MaterializedFiles>, JournalError> {
        if !view.info().finished {
            return Ok(None);
        }
        if abandoned(view)? {
            // Settlement seals the interrupted history without acquiring a
            // recording writer. Reconstruct evidence from that immutable cut.
            return Ok(Some(materialize(view)?.0));
        }
        let snapshot = read_final(view)?;
        let mut files = MaterializedFiles::default();
        let outputs = view.attachments(OUTPUTS)?;
        if outputs.len() != snapshot.file_count {
            return Err(JournalError::Corrupt(format!(
                "inconsistent output count for run {}",
                view.head().id.get()
            )));
        }
        for file in outputs {
            let (chain, path): (Option<String>, String) = serde_json::from_str(&file.name)?;
            let target = match chain {
                Some(chain) => files.stores.entry(chain).or_default(),
                None => &mut files.vfs,
            };
            if target.insert(path, file.bytes).is_some() {
                return Err(JournalError::Corrupt("duplicate output name".into()));
            }
        }
        Ok(Some(files))
    }
}

fn abandoned(view: &dyn ArchiveView) -> Result<bool, JournalError> {
    let summary: Summary = serde_json::from_str(&view.info().summary)?;
    Ok(summary.outcome.is_some_and(|outcome| outcome.abandoned))
}

fn read_final(view: &dyn ArchiveView) -> Result<Final, JournalError> {
    let attachments = view.attachments(FINAL)?;
    let [snapshot] = attachments.as_slice() else {
        return Err(JournalError::Corrupt(format!(
            "missing final snapshot for run {}",
            view.head().id.get()
        )));
    };
    Ok(serde_json::from_slice(&snapshot.bytes)?)
}

fn materialize(
    view: &dyn ArchiveView,
) -> Result<(MaterializedFiles, BTreeSet<String>), JournalError> {
    let end = usize::try_from(view.head().end.0)
        .map_err(|_| JournalError::Corrupt("invalid record count".into()))?;
    let mut files = Materializer::default();
    super::history::visit_entries(view, 0, end, |index, entry| {
        files.push(&super::decode(entry, index)?.record)
    })?;
    files.finish()
}

impl DbWriter {
    pub(crate) fn ready(
        &mut self,
        fields: &mut Value,
        catalog: &runvil_types::ModelCatalog,
        selection: &runvil_types::ModelSelection,
    ) -> Result<(), JournalError> {
        let initial = fields["models"].is_null();
        if initial {
            fields["models"] = Value::from(self.id());
        }
        let mut batch = metadata(fields, self.source_count)?;
        if initial {
            batch.attachments.push(super::models::attachment(
                "initial".into(),
                catalog,
                selection,
            )?);
        }
        self.commit(&batch)
    }
    pub(crate) fn set_metadata(&mut self, fields: &Value) -> Result<(), JournalError> {
        self.commit(&metadata(fields, self.source_count)?)
    }

    pub(crate) fn end_archive(
        &mut self,
        status: &str,
        result: &str,
        paused_at_seq: Option<usize>,
        unread: &[String],
        failure: Option<&Value>,
    ) -> Result<(), JournalError> {
        if self.summary.outcome.is_some() {
            return Err(JournalError::RunEnded(self.id()));
        }
        let cut = paused_at_seq.map_or(self.end.0, |cut| cut as u64);
        if cut > self.end.0 {
            return Err(JournalError::Corrupt(
                "pause beyond the end of the run".into(),
            ));
        }
        let mut projection = Materializer::default();
        for (_, record) in self.outputs.records.iter().take_while(|(at, _)| *at < cut) {
            projection.push(record)?;
        }
        let (files, vfs_unavailable) = projection.finish()?;

        let outcome = Outcome {
            status: status.to_owned(),
            result: result.to_owned(),
            ended_at: now_ms(),
            paused_at_seq: paused_at_seq.map(|n| n as u64),
            abandoned: false,
        };
        let mut attachments = Vec::new();
        for (chain, entries) in files
            .stores
            .into_iter()
            .map(|(chain, files)| (Some(chain), files))
            .chain([(None, files.vfs)])
        {
            for (path, bytes) in entries {
                attachments.push(Attachment {
                    group: OUTPUTS.into(),
                    name: serde_json::to_string(&(&chain, path))?,
                    bytes,
                });
            }
        }
        attachments.push(Attachment {
            group: FINAL.into(),
            name: "snapshot".into(),
            bytes: serde_json::to_vec(&Final {
                unread: unread.to_vec(),
                failure: failure.cloned(),
                vfs_unavailable,
                file_count: attachments.len(),
            })?,
        });
        let terminal = serde_json::to_string(&outcome)?;
        self.summary.outcome = Some(outcome);
        let summary = serde_json::to_string(&self.summary);
        let outcome = self.summary.outcome.take();
        self.commit(&ArchiveBatch {
            changes: Batch {
                terminal: Some(terminal),
                ..Batch::default()
            },
            summary: Some(summary?),
            attachments,
            ..ArchiveBatch::default()
        })?;
        self.summary.outcome = outcome;
        Ok(())
    }
}
