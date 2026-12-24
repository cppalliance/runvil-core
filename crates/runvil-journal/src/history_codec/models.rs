use std::collections::BTreeMap;
use std::num::NonZeroU32;

use runvil::Error;
use runvil::harness::{RunModels, make_recorder_error};
use runvil::model::{
    ModelCatalog, ModelId, ModelInfo, ModelKind, ModelRole, Temperature, ThinkingMode,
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

#[derive(Serialize, Deserialize)]
pub(super) struct Model {
    id: Identity,
    kind: Option<ModelKind>,
    description: String,
    context: Option<NonZeroU32>,
    thinking: Option<String>,
    provider: Option<String>,
    max_output: Option<NonZeroU32>,
    default_temperature: Option<f64>,
    images: bool,
    parallel_tool_calls: bool,
    effort_levels: Vec<String>,
    default_effort: Option<String>,
    adaptive_thinking: bool,
    voices: Vec<String>,
}

impl From<&ModelInfo> for Model {
    fn from(info: &ModelInfo) -> Self {
        Self {
            id: Identity::from(&info.id),
            kind: info.kind,
            description: info.description.clone(),
            context: info.context,
            thinking: info.thinking.map(|mode| match mode {
                ThinkingMode::Never => "never".into(),
                ThinkingMode::Always => "always".into(),
                ThinkingMode::Switchable => "switchable".into(),
            }),
            provider: info.provider.clone(),
            max_output: info.max_output,
            default_temperature: info.default_temperature.map(Temperature::get),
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
    fn rebuild(self) -> Result<ModelInfo, Error> {
        let thinking = self
            .thinking
            .map(|name| ThinkingMode::deserialize(Value::String(name)))
            .transpose()
            .map_err(make_recorder_error)?;
        let default_temperature = self
            .default_temperature
            .map(Temperature::new)
            .transpose()
            .map_err(make_recorder_error)?;
        Ok(ModelInfo {
            id: self.id.rebuild()?,
            kind: self.kind,
            description: self.description,
            context: self.context,
            thinking,
            provider: self.provider,
            max_output: self.max_output,
            default_temperature,
            images: self.images,
            parallel_tool_calls: self.parallel_tool_calls,
            effort_levels: self.effort_levels,
            default_effort: self.default_effort,
            adaptive_thinking: self.adaptive_thinking,
            voices: self.voices,
        })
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
