//! Details supplement the Engine's compact record at the same sequence.
//! The record is also the independent projection checked before replay.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::time::Duration;

use runvil_harness::effect::{Effect, EffectAnswer, PackToolSets, VfsAsker, VfsReceipt};
use runvil_harness::harness::{RecordKind, make_recorder_error};
use runvil_harness::vfs::{VfsError, VfsOutcome};
use runvil_types::{
    Error, InferenceOptions, InferenceRoundId, InferenceRoundOrigin, ModelBinding, ModelDescriptor,
    ModelId, ModelTarget, ToolCallOrigin, ToolDescriptor, ToolId,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::answer;
use crate::inspect::StoredRecord;

mod projection;
#[cfg(test)]
mod tests;

pub(crate) use projection::{matches_detail, matches_payload, semantic_detail};

/// Validated answers, moved to the driver once at their recorded request.
pub(crate) type Answers = HashMap<usize, EffectAnswer>;

#[derive(Serialize)]
struct Binding<'a> {
    id: Option<&'a ModelId>,
    target: &'a ModelTarget,
    alias: &'a str,
    description: &'a str,
    context: Option<NonZeroU32>,
    max_output: Option<NonZeroU32>,
    provider: Option<&'a str>,
    required_thinking: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_context: Option<NonZeroU32>,
    #[serde(
        rename = "binding_options",
        skip_serializing_if = "InferenceOptions::is_empty"
    )]
    caller_options: InferenceOptions,
    requested_options: InferenceOptions,
    options: Option<InferenceOptions>,
    render_info: Option<ModelDescriptor>,
}

impl<'a> Binding<'a> {
    fn new(binding: &'a ModelBinding, options: Option<InferenceOptions>) -> Self {
        let deployment = binding.deployment();
        Self {
            id: deployment,
            target: binding.target(),
            alias: binding.alias(),
            description: binding.description(),
            context: binding.context(),
            max_output: binding.max_output(),
            provider: binding.provider(),
            required_thinking: binding.required_thinking(),
            min_context: binding.minimum_context(),
            caller_options: binding.binding_options().into(),
            requested_options: binding.invocation().into(),
            // A replayed role can lack a deployment. Live dispatch validates
            // the settings against the model that will actually answer.
            options,
            render_info: deployment.map(|_| binding.render_info()),
        }
    }
}

#[derive(Serialize)]
enum Request<'a> {
    Chat {
        binding: Binding<'a>,
        round: InferenceRoundId,
        origin: InferenceRoundOrigin,
        tools: Vec<&'a ToolDescriptor>,
        frozen_tools: Option<&'a Value>,
    },
    Render {
        entry: &'a str,
        binding: Binding<'a>,
        offered: &'a [PackToolSets<ToolDescriptor>],
    },
    ToolCall {
        tool: &'a ToolId,
        alias: &'a str,
        args: &'a Value,
        origin: &'a ToolCallOrigin,
        model: Option<&'a ModelDescriptor>,
        survives_stop: bool,
    },
    Timer(Duration),
    Vfs(&'static str),
}

pub(crate) fn request(effect: &Effect, payload: &Value) -> Result<Value, Error> {
    let detail = match effect {
        Effect::Chat {
            binding,
            messages,
            after,
            tools,
            round,
            frozen_tools,
        } => {
            // The record contains the lossless after/keep/messages delta.
            // Reject an impossible prefix before the projection skips it.
            if let Some((previous, keep)) = *after
                && (previous >= round.id
                    || !usize::try_from(keep).is_ok_and(|n| n <= messages.len()))
            {
                return Err(make_recorder_error("invalid conversation prefix"));
            }
            // Reuse the Engine's effective options from the compact record
            // instead of scanning the conversation again.
            let effective = payload
                .pointer("/Chat/effective")
                .ok_or_else(|| make_recorder_error("record and typed detail disagree"))?;
            let options = Option::<InferenceOptions>::deserialize(effective)
                .map_err(|_| make_recorder_error("record and typed detail disagree"))?;
            Request::Chat {
                binding: Binding::new(binding, options),
                round: round.id,
                origin: round.origin,
                tools: tools.iter().map(AsRef::as_ref).collect(),
                frozen_tools: frozen_tools.as_ref(),
            }
        }
        Effect::Render {
            entry,
            binding,
            offered,
        } => Request::Render {
            entry,
            // A Pack can remove offers. Only Chat knows which tools the
            // model will actually receive after rendering.
            binding: Binding::new(binding, binding.effective_options(false).ok()),
            offered,
        },
        Effect::ToolCall {
            tool,
            alias,
            args,
            origin,
            model,
            survives_stop,
        } => Request::ToolCall {
            tool,
            alias,
            args,
            origin,
            model: model.as_ref(),
            survives_stop: *survives_stop,
        },
        Effect::Timer { duration } => Request::Timer(*duration),
        // The compact record owns the store or mapped parent id and the
        // complete op, including any binary write. Access is a live handle.
        Effect::Vfs { asker, .. } => Request::Vfs(match asker {
            VfsAsker::Lua { .. } => "lua",
            VfsAsker::Tool { .. } => "tool",
        }),
    };
    serde_json::to_value(detail).map_err(make_recorder_error)
}

fn receipt(file: &Result<VfsOutcome, VfsError>) -> Result<VfsReceipt, VfsError> {
    file.as_ref().map(VfsReceipt::of).map_err(Clone::clone)
}

pub(crate) fn answer(
    result: &EffectAnswer,
    file: Option<&Result<VfsOutcome, VfsError>>,
) -> Result<Option<Value>, Error> {
    let detail = match (result, file) {
        (EffectAnswer::VfsReceipt(result), Some(observed)) => {
            if *result != receipt(observed) {
                return Err(make_recorder_error(
                    "file result disagrees with its receipt",
                ));
            }
            serde_json::to_value(observed).map_err(make_recorder_error)?
        }
        (EffectAnswer::VfsReceipt(_), None) => {
            return Err(make_recorder_error("missing observed tool file result"));
        }
        (_, Some(_)) => return Err(make_recorder_error("unexpected tool file result")),
        (EffectAnswer::Chat(result), None) => answer::of_chat(result)?,
        (EffectAnswer::ToolCall(result), None) => answer::of_tool(result)?,
        (EffectAnswer::RenderFailed(error) | EffectAnswer::RenderRefused(error), None) => {
            serde_json::to_value(answer::StoredError::of(error)).map_err(make_recorder_error)?
        }
        (EffectAnswer::Render(sets), None) => {
            // The compact projection stores these whole. Surface any serde
            // failure here before the Engine's infallible projection runs.
            serde_json::to_value(sets).map_err(make_recorder_error)?;
            return Ok(None);
        }
        (EffectAnswer::Timer | EffectAnswer::Dropped | EffectAnswer::Vfs(_), None) => {
            return Ok(None);
        }
    };
    Ok(Some(detail))
}

fn render(raw: &Value) -> Result<EffectAnswer, Error> {
    let mut sets =
        Vec::<PackToolSets<ToolDescriptor>>::deserialize(raw).map_err(make_recorder_error)?;
    // ToolDescriptor skips an absent output schema, but Option<Value> decodes
    // an explicit JSON null as absent too. Preserve that distinction.
    for (i, pack) in sets.iter_mut().enumerate() {
        for (key, tools) in [
            ("static_set", &mut pack.static_set),
            ("dynamic_set", &mut pack.dynamic_set),
        ] {
            for (j, tool) in tools.iter_mut().enumerate() {
                if raw[i][key][j].get("output_schema") == Some(&Value::Null) {
                    tool.output_schema = Some(Value::Null);
                }
            }
        }
    }
    Ok(EffectAnswer::Render(sets))
}

pub(crate) fn restore(stored: &StoredRecord) -> Result<EffectAnswer, Error> {
    let record = &stored.record;
    if record.kind != RecordKind::Answer || record.effect_id.is_none() {
        return Err(make_recorder_error("expected an effect answer with an id"));
    }
    let detail = || {
        stored
            .answer
            .as_ref()
            .map(semantic_detail)
            .ok_or_else(|| make_recorder_error("missing answer detail"))
    };
    let payload = &record.payload;
    let mut observed = None;
    let restored = if payload.get("Chat").is_some() {
        answer::chat(detail()?.as_ref())?
    } else if payload.get("ToolCall").is_some() {
        answer::tool(detail()?.as_ref())?
    } else if let Some(raw) = payload.get("Render") {
        render(raw)?
    } else if payload.get("RenderFailed").is_some() || payload.get("RenderRefused").is_some() {
        let error = answer::StoredError::deserialize(detail()?.as_ref())
            .map_err(make_recorder_error)?
            .rebuild()?;
        if payload.get("RenderRefused").is_some() {
            EffectAnswer::RenderRefused(error)
        } else {
            EffectAnswer::RenderFailed(error)
        }
    } else if payload.get("VfsReceipt").is_some() {
        let file = Result::<VfsOutcome, VfsError>::deserialize(detail()?.as_ref())
            .map_err(make_recorder_error)?;
        let receipt = receipt(&file);
        observed = Some(file);
        EffectAnswer::VfsReceipt(receipt)
    } else if payload == "Timer" {
        EffectAnswer::Timer
    } else if payload == "Dropped" {
        EffectAnswer::Dropped
    } else {
        // Lua Vfs answers are recomputed against the new private store.
        return Err(make_recorder_error("expected a replayable effect answer"));
    };
    // Re-encode both projections to catch fields silently ignored by serde,
    // conflicting variants and missing metadata. Model labels are for display.
    if !matches_payload(record.kind, &restored.record(), payload)
        || !matches_detail(
            record.kind,
            answer(&restored, observed.as_ref())?.as_ref(),
            stored.answer.as_ref(),
        )
    {
        return Err(make_recorder_error(
            "inconsistent recorded answer and detail",
        ));
    }
    Ok(restored)
}
