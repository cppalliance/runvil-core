//! Dispatch can happen long after the request was recorded. A fork may even
//! dispatch it to a different provider. Associate attempts at answer time.

use std::collections::HashMap;

use runvil_harness::harness::{Record, RecordKind};
use runvil_types::{InferenceOptions, InferenceRoundId, ModelBinding, ModelTarget};
use serde_json::{Value, json};

#[derive(Default)]
pub(super) struct Rounds {
    outstanding: HashMap<u64, InferenceRoundId>,
    attempts: HashMap<(u64, InferenceRoundId), Value>,
}

impl Rounds {
    pub(super) fn requested(&mut self, id: u64, round: InferenceRoundId) {
        self.outstanding.insert(id, round);
    }

    pub(super) fn dispatched(
        &mut self,
        id: u64,
        round: InferenceRoundId,
        binding: &ModelBinding,
        options: &InferenceOptions,
    ) {
        let model = binding.id();
        let mut attempt = json!({
            "slug": format!("{}/{}", model.server(), model.name()),
            "provider": binding.provider().unwrap_or_else(|| model.server()),
            "requested_model": model.name(),
        });
        match binding.target() {
            ModelTarget::Role { role } => attempt["role"] = json!(role),
            ModelTarget::RoleMember { role, index, .. } => {
                attempt["role"] = json!(role);
                attempt["member_index"] = json!(index);
            }
            _ => {}
        }
        if !options.is_empty() {
            attempt["effective"] = json!(options);
        }
        self.attempts.insert((id, round), attempt);
    }

    pub(super) fn observe(&mut self, record: &Record, detail: &mut Option<Value>) {
        let Some(id) = record.effect_id else { return };
        if record.kind == RecordKind::Answer
            && let Some(round) = self.outstanding.remove(&id)
            && let Some(mut attempt) = self.attempts.remove(&(id, round))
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
