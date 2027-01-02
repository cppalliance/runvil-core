use std::collections::BTreeMap;

use runvil_harness::harness::{Control, ControlPoint, StopAt, StopCheck};
use runvil_journal::{ArchiveView, Attachment, Note};
use runvil_types::{
    InferenceOptions, ModelBindingOptions, ModelCatalog, ModelDescriptor, ModelId, ModelRole,
    ModelRoleMember, ModelSelection, RoleAssignment,
};
use serde::Deserialize;
use serde_json::json;

use super::{ArchiveBatch, Db, DbWriter, JournalError};

pub(crate) type Models = (ModelCatalog, ModelSelection);
pub(crate) type Controls = Vec<(ControlPoint, Control)>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    version: u32,
    descriptors: Vec<ModelDescriptor>,
    selected: Option<ModelId>,
    roles: BTreeMap<ModelRole, ModelId>,
    #[serde(default)]
    role_options: BTreeMap<ModelRole, ModelBindingOptions>,
    #[serde(default)]
    role_lists: BTreeMap<ModelRole, Vec<ModelRoleMember>>,
}

pub(crate) fn stops(controls: &Controls) -> Vec<StopAt> {
    controls
        .iter()
        .filter_map(|(p, c)| match c {
            Control::Stop(reached) => Some(StopAt {
                after: p.after,
                check: p.check,
                at: p.at,
                reached: *reached,
            }),
            _ => None,
        })
        .collect()
}

fn invalid() -> JournalError {
    JournalError::Corrupt("invalid model snapshot or control reference".into())
}

pub(super) fn attachment(
    name: String,
    catalog: &ModelCatalog,
    selection: &ModelSelection,
) -> Result<Attachment, JournalError> {
    let mut roles = BTreeMap::new();
    let mut options = BTreeMap::new();
    let mut lists = BTreeMap::new();
    for (role, assignment) in &selection.roles {
        match assignment {
            RoleAssignment::Scalar(member) => {
                roles.insert(role, &member.id);
                if !member.options.is_empty() {
                    options.insert(role, &member.options);
                }
            }
            RoleAssignment::List(members) => {
                lists.insert(role, members);
            }
        }
    }
    let mut body = json!({
        "version": 2,
        "descriptors": catalog.models(),
        "selected": selection.selected_model,
        "roles": roles,
    });
    if !options.is_empty() {
        body["role_options"] = serde_json::to_value(options)?;
    }
    if !lists.is_empty() {
        body["role_lists"] = serde_json::to_value(lists)?;
    }
    Ok(Attachment {
        group: "models".into(),
        name,
        bytes: serde_json::to_vec(&body)?,
    })
}

fn decode(bytes: &[u8]) -> Result<Models, JournalError> {
    let mut snapshot: Snapshot = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    if snapshot.version != 2 {
        return Err(invalid());
    }
    let catalog = ModelCatalog::new(snapshot.descriptors).map_err(|_| invalid())?;
    let mut roles = BTreeMap::new();
    for (role, id) in snapshot.roles {
        let options = snapshot.role_options.remove(&role).unwrap_or_default();
        if catalog.get(&id).is_none() || options.validate_pending(None).is_err() {
            return Err(invalid());
        }
        roles.insert(
            role,
            RoleAssignment::Scalar(ModelRoleMember { id, options }),
        );
    }
    if !snapshot.role_options.is_empty() {
        return Err(invalid());
    }
    for (role, members) in snapshot.role_lists {
        if role.is_default() || roles.contains_key(&role) {
            return Err(invalid());
        }
        for member in &members {
            let info = catalog.get(&member.id).ok_or_else(invalid)?;
            if !member.options.is_empty() {
                InferenceOptions::from(&member.options)
                    .resolve_for(info, false)
                    .map_err(|_| invalid())?;
            }
        }
        roles.insert(role, RoleAssignment::List(members));
    }
    if !roles.contains_key(ModelRole::DEFAULT)
        && snapshot
            .selected
            .as_ref()
            .is_some_and(|id| catalog.get(id).is_none())
    {
        return Err(invalid());
    }
    let selection = ModelSelection {
        selected_model: snapshot.selected,
        roles,
    };
    Ok((catalog, selection))
}

#[test]
fn saved_catalog_preserves_image_tool_evidence_and_unavailable_entries() {
    let mut info = ModelDescriptor::new(ModelId::new("test", "artist").unwrap(), "", None, None)
        .with_kind(runvil_types::ModelWorkload::Image)
        .with_deprecation(runvil_types::ModelDeprecation {
            status: "rerouted".into(),
            replacement: Some("artist-v2".into()),
            date: None,
        });
    info.output.image = Some(true);
    info.output.text = Some(false);
    for value in [None, Some(false), Some(true)] {
        info.controls.tools_with_image_input = value;
        let catalog = ModelCatalog::new([info.clone()]).unwrap();
        let file = attachment("initial".into(), &catalog, &ModelSelection::default()).unwrap();
        let (saved, _) = decode(&file.bytes).unwrap();
        assert_eq!(saved, catalog);
    }
}

#[test]
fn explicit_default_shadows_a_missing_fallback() {
    let id = ModelId::new("test", "active").unwrap();
    let catalog = ModelCatalog::new([ModelDescriptor::new(id.clone(), "", None, None)]).unwrap();
    let mut selection = ModelSelection {
        selected_model: Some(ModelId::new("test", "missing").unwrap()),
        roles: BTreeMap::from([(
            ModelRole::default_role(),
            RoleAssignment::Scalar(ModelRoleMember {
                id,
                options: ModelBindingOptions::new(),
            }),
        )]),
    };
    let restore = |s: &ModelSelection| {
        let file = attachment("initial".into(), &catalog, s).unwrap();
        decode(&file.bytes)
    };
    let (_, saved) = restore(&selection).unwrap();
    assert_eq!(saved.selected_model, selection.selected_model);
    assert_eq!(saved.roles, selection.roles);
    selection.roles.clear();
    assert!(matches!(restore(&selection), Err(JournalError::Corrupt(_))));
}

#[test]
fn version_two_preserves_assignment_shapes_and_rejects_invalid_members() {
    let id = ModelId::new("test", "active").unwrap();
    let catalog = ModelCatalog::new([ModelDescriptor::new(id.clone(), "", None, None)]).unwrap();
    let mut fixture =
        json!({"version":2,"descriptors":catalog.models(),"selected":null,"roles":{"writer":id}});
    let restore = |value: &serde_json::Value| decode(&serde_json::to_vec(value).unwrap());
    let check = |value: &serde_json::Value| {
        let (_, selection) = restore(value).unwrap();
        let saved = attachment("initial".into(), &catalog, &selection).unwrap();
        assert_eq!(
            &serde_json::from_slice::<serde_json::Value>(&saved.bytes).unwrap(),
            value
        );
    };
    check(&fixture);
    fixture["role_lists"] = json!({"empty":[],"one":[{"id":id}],"clerks":[{"id":id},{"id":id,"options":{"max_tokens":512}}]});
    check(&fixture);
    for bad in [
        json!({"writer":[]}),
        json!({"default":[]}),
        json!({"clerks":[{"id":{"server":"test","name":"missing"}}]}),
        json!({"clerks":[{"id":id,"options":{"effort":"off"}}]}),
    ] {
        fixture["role_lists"] = bad;
        assert!(matches!(restore(&fixture), Err(JournalError::Corrupt(_))));
    }
    fixture["role_lists"] = json!({"clerks":[]});
    fixture["role_options"] = json!({"clerks":{}});
    assert!(matches!(restore(&fixture), Err(JournalError::Corrupt(_))));
}

#[test]
fn valid_effort_must_be_supported_by_the_recorded_descriptor() {
    let id = ModelId::new("test", "limited").unwrap();
    let info = ModelDescriptor::new(
        id.clone(),
        "",
        None,
        runvil_types::ThinkingSupport::Switchable,
    )
    .with_effort_levels(vec!["low".into()]);
    let mut fixture = json!({
        "version": 2, "descriptors": [info], "selected": null, "roles": {},
        "role_lists": {"clerks": [{"id": id, "options": {"effort": "low"}}]}
    });
    decode(&serde_json::to_vec(&fixture).unwrap()).expect("low is supported");
    fixture["role_lists"]["clerks"][0]["options"]["effort"] = json!("high");
    let bytes = serde_json::to_vec(&fixture).unwrap();
    serde_json::from_slice::<Snapshot>(&bytes).expect("high is a valid effort name");
    assert!(matches!(decode(&bytes), Err(JournalError::Corrupt(_))));
}

#[test]
fn unversioned_and_legacy_version_model_snapshots_are_rejected() {
    let id = ModelId::new("test", "active").unwrap();
    let catalog = ModelCatalog::new([ModelDescriptor::new(id.clone(), "", None, None)]).unwrap();
    for bad in [
        json!({
            "descriptors": catalog.models(),
            "selected": id,
            "roles": {},
        }),
        json!({
            "version": 1,
            "descriptors": catalog.models(),
            "selected": id,
            "roles": {},
        }),
        json!({
            "version": 3,
            "descriptors": catalog.models(),
            "selected": id,
            "roles": {},
        }),
    ] {
        let bytes = serde_json::to_vec(&bad).unwrap();
        assert!(
            matches!(decode(&bytes), Err(JournalError::Corrupt(_))),
            "{bad}"
        );
    }
}

fn load(view: &dyn ArchiveView, name: &str) -> Result<Models, JournalError> {
    let mut matches = view
        .attachments("models")?
        .into_iter()
        .filter(|file| file.name == name);
    let file = matches.next().ok_or_else(invalid)?;
    if matches.next().is_some() {
        return Err(invalid());
    }
    decode(&file.bytes)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Switch {
    kind: String,
    check: u32,
    at: String,
    owner: i64,
    models: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RefusalNote {
    kind: String,
    check: u32,
    at: String,
    error: Option<crate::answer::StoredError>,
}

pub(super) fn is_switch(note: &Note) -> bool {
    serde_json::from_str::<serde_json::Value>(&note.body).is_ok_and(|v| {
        matches!(
            v["kind"].as_str(),
            Some("catalog_switch" | "refusal" | "fail")
        )
    })
}

impl Db {
    pub(super) fn initial(
        &self,
        view: &dyn ArchiveView,
        owner: i64,
    ) -> Result<Models, JournalError> {
        self.resolve(view, owner, "initial", 0)
    }

    fn resolve(
        &self,
        view: &dyn ArchiveView,
        owner: i64,
        name: &str,
        after: u64,
    ) -> Result<Models, JournalError> {
        let mut info = view.info().clone();
        let mut seen = std::collections::HashSet::new();
        while let Some(parent) = &info.parent {
            if parent.end.0 <= after {
                break;
            }
            if !seen.insert(info.id) {
                return Err(invalid());
            }
            info = self.view(parent.parent.get())?.info().clone();
        }
        if info.id.get() != owner {
            return Err(invalid());
        }
        if info.id == view.info().id {
            load(view, name)
        } else {
            load(self.view(owner)?.as_ref(), name)
        }
    }

    pub(super) fn controls(
        &self,
        view: &dyn ArchiveView,
        end: u64,
    ) -> Result<Controls, JournalError> {
        let mut controls = Vec::new();
        if end == 0 {
            return Ok(controls);
        }
        let mut next = (0, 0);
        for note in view.notes(super::Position(0)..super::Position(end))? {
            let after = note.at.0;
            if after > next.0 {
                next = (after, 0);
            }
            if next != (after, note.ordinal) || after >= end {
                return Err(invalid());
            }
            next.1 += 1;
            if is_switch(&note) {
                let raw: serde_json::Value =
                    serde_json::from_str(&note.body).map_err(|_| invalid())?;
                if raw["kind"] == "catalog_switch" {
                    let s: Switch = serde_json::from_str(&note.body).map_err(|_| invalid())?;
                    if s.kind != "catalog_switch" || s.models != format!("{after}:{}", note.ordinal)
                    {
                        return Err(invalid());
                    }
                    let point = ControlPoint {
                        after,
                        check: s.check,
                        at: StopCheck::parse(&s.at).ok_or_else(invalid)?,
                    };
                    let (catalog, selection) = self.resolve(view, s.owner, &s.models, after)?;
                    controls.push((point, Control::Catalog(catalog, selection)));
                } else {
                    let r: RefusalNote = serde_json::from_str(&note.body).map_err(|_| invalid())?;
                    let point = ControlPoint {
                        after,
                        check: r.check,
                        at: StopCheck::parse(&r.at).ok_or_else(invalid)?,
                    };
                    let error = r
                        .error
                        .map(|stored| stored.rebuild().map_err(|_| invalid()))
                        .transpose()?;
                    let control = match r.kind.as_str() {
                        "refusal" => Control::Refusal(error),
                        "fail" => Control::Fail(error.ok_or_else(invalid)?),
                        _ => return Err(invalid()),
                    };
                    controls.push((point, control));
                }
            } else {
                let stop = super::decode_stop(&note)?;
                controls.push((
                    ControlPoint {
                        after,
                        check: stop.check,
                        at: stop.at,
                    },
                    Control::Stop(stop.reached),
                ));
            }
        }
        Ok(controls)
    }
}

pub(super) fn encode_control(
    batch: &mut ArchiveBatch,
    owner: i64,
    point: ControlPoint,
    ordinal: u64,
    control: &Control,
) -> Result<(), JournalError> {
    match control {
        Control::Stop(reached) => {
            if point.check == 0 {
                return Err(JournalError::Corrupt(format!(
                    "invalid stop at record {}",
                    point.after
                )));
            }
            batch.notes.push(
                json!({
                    "kind": "stop",
                    "check": point.check,
                    "at": point.at.as_str(),
                    "reached": reached,
                })
                .to_string(),
            );
        }
        Control::Catalog(catalog, selection) => {
            let name = format!("{}:{ordinal}", point.after);
            batch.notes.push(
                json!({
                    "kind": "catalog_switch",
                    "check": point.check,
                    "at": point.at.as_str(),
                    "owner": owner,
                    "models": name,
                })
                .to_string(),
            );
            batch
                .attachments
                .push(attachment(name, catalog, selection)?);
        }
        Control::Fail(e) => {
            let stored = Some(crate::answer::StoredError::of(e));
            batch.notes.push(
                json!({
                    "kind": "fail",
                    "check": point.check,
                    "at": point.at.as_str(),
                    "error": stored,
                })
                .to_string(),
            );
        }
        Control::Refusal(error) => {
            let stored = error.as_ref().map(crate::answer::StoredError::of);
            batch.notes.push(
                json!({
                    "kind": "refusal",
                    "check": point.check,
                    "at": point.at.as_str(),
                    "error": stored,
                })
                .to_string(),
            );
        }
        Control::Cancel | Control::CancelWithWake(_) => return Err(invalid()),
    }
    Ok(())
}

impl DbWriter {
    pub(crate) fn switch(
        &mut self,
        point: ControlPoint,
        catalog: &ModelCatalog,
        selection: &ModelSelection,
    ) -> Result<(), JournalError> {
        if point.after != self.end.0 {
            return Err(invalid());
        }
        let mut batch = ArchiveBatch::default();
        encode_control(
            &mut batch,
            self.id(),
            point,
            self.ordinal,
            &Control::Catalog(catalog.clone(), selection.clone()),
        )?;
        self.commit(&batch)
    }

    pub(crate) fn refusal(
        &mut self,
        point: ControlPoint,
        control: &Control,
    ) -> Result<(), JournalError> {
        if point.after != self.end.0 || !matches!(control, Control::Fail(_) | Control::Refusal(_)) {
            return Err(invalid());
        }
        let mut batch = ArchiveBatch::default();
        encode_control(&mut batch, self.id(), point, self.ordinal, control)?;
        self.commit(&batch)
    }
}
