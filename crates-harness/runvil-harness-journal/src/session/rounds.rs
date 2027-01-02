//! Dispatch can happen long after the request was recorded. A fork may even
//! dispatch it to a different provider. Associate attempts at answer time.

use std::collections::HashMap;

use runvil_harness::harness::{Record, RecordKind};
use runvil_types::{InferenceOptions, InferenceRoundId, ModelBinding, ModelTarget};
use serde_json::{Value, json};

#[derive(Default)]
pub(super) struct Rounds {
    outstanding: HashMap<u64, PendingRound>,
}

struct PendingRound {
    round: InferenceRoundId,
    attempt: Option<Value>,
}

impl Rounds {
    pub(super) fn requested(&mut self, id: u64, round: InferenceRoundId) {
        self.outstanding.insert(
            id,
            PendingRound {
                round,
                attempt: None,
            },
        );
    }

    pub(super) fn dispatched(
        &mut self,
        id: u64,
        round: InferenceRoundId,
        binding: &ModelBinding,
        options: &InferenceOptions,
    ) {
        let Some(pending) = self.outstanding.get_mut(&id) else {
            return;
        };
        if pending.round != round {
            return;
        }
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
        pending.attempt = Some(attempt);
    }

    pub(super) fn observe(&mut self, record: &Record, detail: &mut Option<Value>) {
        let Some(id) = record.effect_id else { return };
        if record.kind == RecordKind::Answer
            && let Some(mut attempt) = self.outstanding.remove(&id).and_then(|r| r.attempt)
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

#[cfg(test)]
mod tests {
    use runvil_types::{ModelDescriptor, ModelId};

    use super::*;

    fn answer(id: u64) -> Record {
        Record {
            task_id: "0".into(),
            task_seq: 1,
            kind: RecordKind::Answer,
            effect_id: Some(id),
            payload: Value::Null,
        }
    }

    fn model(name: &str) -> ModelBinding {
        ModelBinding::catalog(ModelDescriptor::new(
            ModelId::new("test", name).unwrap(),
            "",
            None,
            None,
        ))
    }

    #[test]
    fn withdrawal_only_records_an_attempt_after_matching_dispatch() {
        let mut rounds = Rounds::default();
        let round = InferenceRoundId::new(2);
        let other = InferenceRoundId::new(3);
        let options = InferenceOptions::default();
        rounds.requested(7, round);
        rounds.requested(9, other);
        rounds.dispatched(7, round, &model("issued"), &options);
        rounds.dispatched(7, other, &model("wrong-round"), &options);
        rounds.dispatched(9, round, &model("wrong-effect"), &options);

        let mut detail = None;
        rounds.observe(&answer(9), &mut detail);
        assert!(detail.is_none());
        rounds.observe(&answer(7), &mut detail);
        let detail = detail.unwrap();
        assert_eq!(detail["attribution"]["status"], "dropped");
        assert_eq!(detail["attribution"]["slug"], "test/issued");
        rounds.dispatched(7, round, &model("late"), &options);
        assert!(rounds.outstanding.is_empty());
    }

    #[test]
    fn parallel_answers_consume_only_their_own_dispatch() {
        let mut rounds = Rounds::default();
        for (id, name) in [(7, "first"), (9, "second")] {
            let round = InferenceRoundId::new(id - 3);
            rounds.requested(id, round);
            rounds.dispatched(id, round, &model(name), &InferenceOptions::default());
        }
        let mut failed = Some(json!({"Err": {}}));
        rounds.observe(&answer(9), &mut failed);
        let failed = failed.unwrap();
        assert_eq!(failed["attribution"]["status"], "failed");
        assert_eq!(failed["attribution"]["slug"], "test/second");

        let mut ok = Some(json!({"Ok": {}, "attribution": {"reported_model": "served"}}));
        rounds.observe(&answer(7), &mut ok);
        let ok = ok.unwrap();
        assert_eq!(ok["attribution"]["status"], "answered");
        assert_eq!(ok["attribution"]["slug"], "test/first");
        assert_eq!(ok["attribution"]["reported_model"], "served");
        assert!(rounds.outstanding.is_empty());
    }
}
