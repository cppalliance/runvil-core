use std::num::NonZeroU32;

use runvil_types::{
    ModelControls, ModelDescriptor, ModelId, ModelWorkload, SamplingTemperature, ThinkingSupport,
};
use serde::Serialize;

#[derive(Serialize)]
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

#[derive(Serialize)]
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
