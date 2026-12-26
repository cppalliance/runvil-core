//! Lua can run ahead of the recorder while events are buffered. Attach each
//! check to the next event or effect in its task, never to the first flushed
//! event of the batch (which may still belong to the previous section).

use std::collections::HashMap;

use runvil::harness::{Record, RecordKind, make_recorder_error};
use runvil_types::{Error, ModelDecisions};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Key, Shared, State, Stored, key};
use crate::answer::StoredError;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    input: Value,
    outcome: Result<Value, StoredError>,
}

pub(super) struct Decisions {
    saved: HashMap<Key, (usize, usize)>,
    pending: HashMap<Key, Vec<Value>>,
    pub(super) resumed: bool,
}

impl Decisions {
    pub(super) fn new(rows: &[Stored], resumed: bool) -> Self {
        let saved = rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| {
                row.answer.as_ref()?.get("model_decisions")?;
                Some((key(&row.record), (index, 0)))
            })
            .collect();
        Self {
            saved,
            pending: HashMap::new(),
            resumed,
        }
    }
}

impl State {
    fn next_check(&mut self, position: &Key, input: &Value) -> Result<Option<Decision>, Error> {
        let Some((index, consumed)) = self.decisions.saved.get_mut(position) else {
            return Ok(None);
        };
        let saved = self.old[*index]
            .answer
            .as_ref()
            .and_then(|detail| detail["model_decisions"].get(*consumed))
            .ok_or_else(|| make_recorder_error("unexpected model decision"))?;
        let choice = Decision::deserialize(saved).map_err(make_recorder_error)?;
        if choice.input != *input {
            return Err(make_recorder_error("model decision input changed"));
        }
        *consumed += 1;
        Ok(Some(choice))
    }

    pub(super) fn finish_checks(
        &mut self,
        record: &Record,
        detail: &mut Option<Value>,
    ) -> Result<(), Error> {
        // Answers reuse the request's sequence number.
        if record.kind == RecordKind::Answer {
            return Ok(());
        }
        let position = key(record);
        if let Some((index, consumed)) = self.decisions.saved.remove(&position) {
            let batch = self.old[index]
                .answer
                .as_ref()
                .and_then(|fields| fields["model_decisions"].as_array());
            if index != self.cursor
                || batch.is_none_or(|batch| batch.len() != consumed || batch.is_empty())
            {
                return Err(make_recorder_error("missing model decision"));
            }
        }
        if let Some(batch) = self.decisions.pending.remove(&position) {
            let fields = detail.get_or_insert(Value::Null);
            if !fields.is_null() && !fields.is_object() {
                return Err(make_recorder_error(
                    "unexpected record detail for model decision",
                ));
            }
            fields["model_decisions"] = Value::Array(batch);
        }
        Ok(())
    }
}

impl ModelDecisions for Shared {
    fn replaying(&self) -> bool {
        self.state().decisions.resumed
    }

    fn decide(
        &self,
        task: &str,
        seq: u32,
        input: Value,
        live: &mut dyn FnMut() -> Result<Value, Error>,
    ) -> Result<Value, Error> {
        let position = (task.to_owned(), seq);
        {
            let mut state = self.state();
            if let Some(reason) = &state.divergence {
                return Err(make_recorder_error(reason.clone()));
            }
            if state.cursor < state.old.len() {
                match state.next_check(&position, &input) {
                    Ok(Some(choice)) => {
                        return match choice.outcome {
                            Ok(value) => Ok(value),
                            Err(error) => Err(error.rebuild()?),
                        };
                    }
                    // A new section can start before earlier events flush.
                    // Its decisions belong to the child if the cutoff is here.
                    Ok(None) => {}
                    Err(error) => {
                        // A prompt can catch a refusal. A mismatch must also stop
                        // the recorder before any live performer can be released.
                        let reason = format!("replay diverged at record {}: {error}", state.cursor);
                        state.divergence = Some(reason.clone());
                        self.progress
                            .send_modify(|progress| progress.diverged = true);
                        return Err(make_recorder_error(reason));
                    }
                }
            }
        }
        let outcome = live();
        let decision = Decision {
            input,
            outcome: outcome.as_ref().cloned().map_err(StoredError::of),
        };
        let saved = serde_json::to_value(decision).map_err(make_recorder_error)?;
        self.state()
            .decisions
            .pending
            .entry(position)
            .or_default()
            .push(saved);
        outcome
    }
}
