//! Details supplement the Engine's compact record at the same sequence.
//! The record is also the independent projection checked before replay.

use std::num::NonZeroU32;
use std::time::Duration;

use runvil::effect::{Effect, EffectAnswer, PackToolSets, ToolCallOrigin, VfsAsker, VfsReceipt};
use runvil::event::ReplyOrigin;
use runvil::harness::{RecordKind, make_recorder_error};
use runvil::ids::RoundId;
use runvil::model::{InferenceOptions, ModelBinding, Role};
use runvil::vfs::{VfsError, VfsOutcome};
use runvil::{Error, ToolId, ToolInfo};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::answer;
use crate::inspect::StoredRecord;

mod failure;
mod file;
mod models;
#[cfg(test)]
mod tests;

use models::{Identity, Model};
pub(crate) use models::{checked_roles, decode_models, decode_selection, encode_models};

#[derive(Serialize)]
struct Binding<'a> {
    id: Identity,
    alias: &'a str,
    description: &'a str,
    context: Option<NonZeroU32>,
    max_output: Option<NonZeroU32>,
    provider: Option<&'a str>,
    required_thinking: Option<bool>,
    requested_options: InferenceOptions,
    options: InferenceOptions,
    render_info: Model,
}

impl<'a> Binding<'a> {
    fn new(binding: &'a ModelBinding, has_tools: bool) -> Result<Self, Error> {
        Ok(Self {
            id: Identity::from(binding.id()),
            alias: binding.alias(),
            description: binding.description(),
            context: binding.context(),
            max_output: binding.max_output(),
            provider: binding.provider(),
            required_thinking: binding.required_thinking(),
            requested_options: binding.invocation().into(),
            options: binding
                .effective_options(has_tools)
                .map_err(make_recorder_error)?,
            render_info: Model::from(&binding.render_info()),
        })
    }
}

#[derive(Serialize)]
enum Request<'a> {
    Chat {
        binding: Binding<'a>,
        round: RoundId,
        origin: ReplyOrigin,
        tools: Vec<&'a ToolInfo>,
        frozen_tools: Option<&'a Value>,
    },
    Render {
        entry: &'a str,
        binding: Binding<'a>,
        offered: &'a [PackToolSets<ToolInfo>],
    },
    ToolCall {
        tool: &'a ToolId,
        alias: &'a str,
        args: &'a Value,
        origin: &'a ToolCallOrigin,
        model: Option<Model>,
        survives_stop: bool,
    },
    Timer(Duration),
    Vfs(&'static str),
}

pub(crate) fn request(effect: &Effect) -> Result<Value, Error> {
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
            // A follow-up can contain a tool exchange even without definitions
            // on this round. Check the whole history, including the kept prefix.
            let has_tools = !tools.is_empty()
                || messages.iter().any(|message| {
                    message.role == Role::Tool || message.tool_calls().next().is_some()
                });
            Request::Chat {
                binding: Binding::new(binding, has_tools)?,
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
            binding: Binding::new(binding, false)?,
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
            model: model.as_ref().map(Model::from),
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
            file::encode(observed)?
        }
        (EffectAnswer::VfsReceipt(_), None) => {
            return Err(make_recorder_error("missing observed tool file result"));
        }
        (_, Some(_)) => return Err(make_recorder_error("unexpected tool file result")),
        (EffectAnswer::Chat(result), None) => answer::of_chat(result)?,
        (EffectAnswer::ToolCall(result), None) => answer::of_tool(result)?,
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
    let mut sets = Vec::<PackToolSets<ToolInfo>>::deserialize(raw).map_err(make_recorder_error)?;
    // ToolInfo skips an absent output schema, but Option<Value> decodes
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
            .ok_or_else(|| make_recorder_error("missing answer detail"))
    };
    let payload = &record.payload;
    let mut observed = None;
    let restored = if payload.get("Chat").is_some() {
        answer::chat(detail()?)?
    } else if payload.get("ToolCall").is_some() {
        answer::tool(detail()?)?
    } else if let Some(raw) = payload.get("Render") {
        render(raw)?
    } else if payload.get("VfsReceipt").is_some() {
        let file = file::decode(detail()?)?;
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
    // Require both projections to be exact. This also catches fields silently
    // ignored by serde, conflicting variants and missing optional metadata.
    if restored.record() != *payload || answer(&restored, observed.as_ref())? != stored.answer {
        return Err(make_recorder_error(
            "inconsistent recorded answer and detail",
        ));
    }
    Ok(restored)
}
