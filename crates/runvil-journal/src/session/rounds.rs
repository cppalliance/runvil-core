//! Dispatch can happen long after the request was recorded. A fork may even
//! dispatch it to a different provider. Associate attempts at answer time.

use std::collections::HashMap;

use runvil_harness::harness::{Record, RecordKind};
use runvil_types::{InferenceRoundId, ModelBinding};
use serde_json::{Value, json};

#[derive(Default)]
pub(super) struct Rounds {
    outstanding: HashMap<u64, InferenceRoundId>,
    attempts: HashMap<InferenceRoundId, Value>,
}

impl Rounds {
    pub(super) fn dispatched(&mut self, round: InferenceRoundId, binding: &ModelBinding) {
        self.attempts.insert(
            round,
            json!({
                "provider": binding.provider().unwrap_or_else(|| binding.id().server()),
                "requested_model": binding.id().name(),
            }),
        );
    }

    pub(super) fn observe(&mut self, record: &Record, detail: &mut Option<Value>) {
        let Some(id) = record.effect_id else { return };
        if record.kind == RecordKind::Effect {
            if let Some(round) = record
                .payload
                .pointer("/Chat/round")
                .and_then(Value::as_u64)
            {
                self.outstanding.insert(id, InferenceRoundId::new(round));
            }
        } else if record.kind == RecordKind::Answer
            && let Some(round) = self.outstanding.remove(&id)
            && let Some(mut attempt) = self.attempts.remove(&round)
        {
            let fields = detail.get_or_insert(Value::Null);
            attempt["status"] = if fields.get("Ok").is_some() {
                "answered"
            } else if fields.get("Err").is_some() {
                "failed"
            } else {
                "dropped"
            }
            .into();
            if let Some(reported) = fields.pointer("/attribution/reported_model") {
                attempt["reported_model"] = reported.clone();
            }
            fields["attribution"] = attempt;
        }
    }
}
