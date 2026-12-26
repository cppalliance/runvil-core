use std::collections::BTreeMap;
use std::num::NonZeroU32;

use runvil::harness::{RunModels, make_recorder_error};
use runvil_types::{
    Error, ModelCatalog, ModelControls, ModelDescriptor, ModelId, ModelRole, ModelSelection,
    ModelWorkload, SamplingTemperature, ThinkingSupport,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize, Deserialize)]
pub(super) struct Identity {
    server: String,
    name: String,
}

impl From<&ModelId> for Identity {
    fn from(id: &ModelId) -> Self {
        Self {
            server: id.server().into(),
            name: id.name().into(),
        }
    }
}

impl Identity {
    fn rebuild(self) -> Result<ModelId, Error> {
        ModelId::new(self.server, self.name).map_err(make_recorder_error)
    }
}

// Unlike the snapshot, the configuration is not checked by re-encoding it.
// Require the exact identity object, not a positional pair or extra fields.
fn configured_id(value: &Value) -> Result<ModelId, Error> {
    if value.as_object().is_none_or(|fields| fields.len() != 2) {
        return Err(make_recorder_error(
            "a recorded model id requires exactly server and name",
        ));
    }
    Identity::deserialize(value)
        .map_err(make_recorder_error)?
        .rebuild()
}

pub(crate) fn decode_selection(config: &Value) -> Result<ModelSelection, Error> {
    // Null leaves selection open. A missing field is an incomplete archive.
    let selected_model = match config
        .get("selected_model")
        .ok_or_else(|| make_recorder_error("missing recorded selected_model"))?
    {
        Value::Null => None,
        id => Some(configured_id(id)?),
    };
    let mut role_models = BTreeMap::new();
    let roles = config["role_models"]
        .as_object()
        .ok_or_else(|| make_recorder_error("recorded role_models must be an object"))?;
    for (name, id) in roles {
        let role =
            ModelRole::deserialize(Value::String(name.clone())).map_err(make_recorder_error)?;
        role_models.insert(role, configured_id(id)?);
    }
    Ok(ModelSelection {
        selected_model,
        role_models,
    })
}

// Keep the requested settings intact for restoration. A run interrupted
// before discovery can have choices but still need a catalog.
pub(crate) fn checked_roles(
    selection: &ModelSelection,
    models: Option<&RunModels>,
) -> Option<BTreeMap<ModelRole, ModelId>> {
    let mut effective = selection.role_models.clone();
    let first = || models?.1.models().first().map(ModelDescriptor::id);
    if let Some(default) = selection.selected_model.as_ref().or_else(first) {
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
        return None;
    }
    Some(effective)
}

#[derive(Serialize, Deserialize)]
pub(super) struct Model {
    id: Identity,
    kind: Option<ModelWorkload>,
    description: String,
    context: Option<NonZeroU32>,
    controls: ModelControls,
    thinking: Option<ThinkingSupport>,
    provider: Option<String>,
    max_output: Option<NonZeroU32>,
    default_temperature: Option<SamplingTemperature>,
    images: bool,
    parallel_tool_calls: bool,
    effort_levels: Vec<String>,
    default_effort: Option<String>,
    adaptive_thinking: bool,
    voices: Vec<String>,
}

impl From<&ModelDescriptor> for Model {
    fn from(info: &ModelDescriptor) -> Self {
        Self {
            id: Identity::from(&info.id),
            kind: info.kind,
            description: info.description.clone(),
            context: info.context,
            controls: info.controls.clone(),
            thinking: info.thinking,
            provider: info.provider.clone(),
            max_output: info.max_output,
            default_temperature: info.default_temperature,
            images: info.images,
            parallel_tool_calls: info.parallel_tool_calls,
            effort_levels: info.effort_levels.clone(),
            default_effort: info.default_effort.clone(),
            adaptive_thinking: info.adaptive_thinking,
            voices: info.voices.clone(),
        }
    }
}

impl Model {
    fn rebuild(self) -> Result<ModelDescriptor, Error> {
        let mut info = ModelDescriptor::new(
            self.id.rebuild()?,
            self.description,
            self.context,
            self.thinking,
        )
        .with_controls(self.controls)
        .with_kind(self.kind)
        .with_max_output(self.max_output)
        .with_default_temperature(self.default_temperature)
        .with_images(self.images)
        .with_parallel_tool_calls(self.parallel_tool_calls)
        .with_effort_levels(self.effort_levels)
        .with_adaptive_thinking(self.adaptive_thinking)
        .with_voices(self.voices);
        info.provider = self.provider;
        info.default_effort = self.default_effort;
        Ok(info)
    }
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    catalog: Vec<Model>,
    roles: BTreeMap<String, Identity>,
}

pub(crate) fn encode_models((roles, catalog): &RunModels) -> Result<Value, Error> {
    if !catalog.models().is_empty() && !roles.contains_key(&ModelRole::Default) {
        return Err(make_recorder_error("missing effective default model"));
    }
    let mut assignments = BTreeMap::new();
    for (role, info) in roles {
        if catalog.get(info.id()) != Some(info) {
            return Err(make_recorder_error(
                "effective role disagrees with its catalog model",
            ));
        }
        assignments.insert(role.as_str().to_owned(), Identity::from(info.id()));
    }
    serde_json::to_value(Snapshot {
        catalog: catalog.models().iter().map(Model::from).collect(),
        roles: assignments,
    })
    .map_err(make_recorder_error)
}

pub(crate) fn decode_models(raw: &Value) -> Result<RunModels, Error> {
    let saved = Snapshot::deserialize(raw).map_err(make_recorder_error)?;
    let entries = saved
        .catalog
        .into_iter()
        .map(Model::rebuild)
        .collect::<Result<Vec<_>, _>>()?;
    let catalog = ModelCatalog::new(entries).map_err(make_recorder_error)?;
    let mut roles = BTreeMap::new();
    for (name, identity) in saved.roles {
        let role = ModelRole::deserialize(Value::String(name)).map_err(make_recorder_error)?;
        let info = catalog
            .get(&identity.rebuild()?)
            .ok_or_else(|| make_recorder_error("recorded role points outside the catalog"))?;
        roles.insert(role, info.clone());
    }
    let models = (roles, catalog);
    // Unknown metadata is stored as explicit nulls. A missing field could
    // instead be an incomplete snapshot, which must never drive live work.
    if encode_models(&models)? != *raw {
        return Err(make_recorder_error(
            "incomplete or incompatible model snapshot",
        ));
    }
    Ok(models)
}
