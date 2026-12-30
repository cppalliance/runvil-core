//! Details supplement the Engine's compact record at the same sequence.
//! The record is also the independent projection checked before replay.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::time::Duration;

use runvil_context::{SharedItem, chat_has_tools};
use runvil_harness::effect::{
    Effect, EffectAnswer, ModelQuery, ModelQueryAnswer, PackToolSets, VfsAsker, VfsReceipt,
};
use runvil_harness::harness::{RecordKind, make_recorder_error};
use runvil_harness::vfs::{VfsError, VfsOutcome};
use runvil_types::{
    Error, InferenceOptions, InferenceRoundId, InferenceRoundOrigin, ModelBinding, ModelDescriptor,
    ModelId, ToolCallOrigin, ToolDescriptor, ToolId,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::answer;
use crate::inspect::StoredRecord;

mod projection;
#[cfg(test)]
mod tests;

pub(crate) use projection::{matches_detail, matches_payload, semantic_detail};

#[derive(Serialize)]
struct Binding<'a> {
    id: Option<&'a ModelId>,
    alias: &'a str,
    description: &'a str,
    context: Option<NonZeroU32>,
    max_output: Option<NonZeroU32>,
    provider: Option<&'a str>,
    required_thinking: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_context: Option<NonZeroU32>,
    requested_options: InferenceOptions,
    options: Option<InferenceOptions>,
    render_info: Option<ModelDescriptor>,
}

impl<'a> Binding<'a> {
    fn new(binding: &'a ModelBinding, has_tools: bool) -> Self {
        let deployment = binding.deployment();
        Self {
            id: deployment,
            alias: binding.alias(),
            description: binding.description(),
            context: binding.context(),
            max_output: binding.max_output(),
            provider: binding.provider(),
            required_thinking: binding.required_thinking(),
            min_context: binding.minimum_context(),
            requested_options: binding.invocation().into(),
            // A replayed role can lack a deployment. Live dispatch validates
            // the settings against the model that will actually answer.
            options: binding.effective_options(has_tools).ok(),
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
    Models(&'a ModelQuery),
}

#[derive(Clone, Copy)]
pub(crate) struct ChatMessages<'a> {
    pub(crate) round: InferenceRoundId,
    after: Option<(InferenceRoundId, usize)>,
    messages: &'a [SharedItem],
}

#[derive(Default)]
pub(crate) struct ChatTools {
    first: HashMap<InferenceRoundId, Option<usize>>,
    #[cfg(test)]
    visits: usize,
}

impl ChatTools {
    pub(crate) fn has_exchange(&mut self, chat: ChatMessages<'_>) -> bool {
        // The first exchange answers the question for every prefix. A missing
        // round differs from a known tool-free round: scan from the start.
        let (start, retained) = chat
            .after
            .and_then(|(previous, keep)| {
                self.first
                    .get(&previous)
                    .map(|&first| (keep, first.filter(|&index| index < keep)))
            })
            .unwrap_or((0, None));
        let first = retained.or_else(|| {
            (start..chat.messages.len()).find(|&index| {
                #[cfg(test)]
                {
                    self.visits += 1;
                }
                chat_has_tools::<()>(std::slice::from_ref(&chat.messages[index]), &[])
            })
        });
        self.first.insert(chat.round, first);
        first.is_some()
    }
}

#[cfg(test)]
pub(crate) fn request(effect: &Effect) -> Result<Value, Error> {
    request_with_history(effect, |chat| ChatTools::default().has_exchange(chat))
}

pub(crate) fn request_with_history(
    effect: &Effect,
    has_exchange: impl FnOnce(ChatMessages<'_>) -> bool,
) -> Result<Value, Error> {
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
            let after = match *after {
                Some((previous, keep)) => {
                    let keep = usize::try_from(keep)
                        .ok()
                        .filter(|&n| previous < round.id && n <= messages.len())
                        .ok_or_else(|| make_recorder_error("invalid conversation prefix"))?;
                    Some((previous, keep))
                }
                None => None,
            };
            // Offers apply only to this round. Always index the messages,
            // even when an offer already makes the current request use tools.
            let exchange = has_exchange(ChatMessages {
                round: round.id,
                after,
                messages,
            });
            Request::Chat {
                binding: Binding::new(binding, exchange || !tools.is_empty()),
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
            binding: Binding::new(binding, false),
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
        Effect::Models(query) => Request::Models(query),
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
        (EffectAnswer::RenderFailed(error), None) => {
            serde_json::to_value(answer::StoredError::of(error)).map_err(make_recorder_error)?
        }
        (EffectAnswer::Render(sets), None) => {
            // The compact projection stores these whole. Surface any serde
            // failure here before the Engine's infallible projection runs.
            serde_json::to_value(sets).map_err(make_recorder_error)?;
            return Ok(None);
        }
        (EffectAnswer::Models(models), None) => {
            serde_json::to_value(models).map_err(make_recorder_error)?;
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
    } else if let Some(raw) = payload.get("Models") {
        let models = ModelQueryAnswer::deserialize(raw).map_err(make_recorder_error)?;
        EffectAnswer::Models(models)
    } else if payload.get("RenderFailed").is_some() {
        let error =
            answer::StoredError::deserialize(detail()?.as_ref()).map_err(make_recorder_error)?;
        EffectAnswer::RenderFailed(error.rebuild()?)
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
