//! Only the archive codec interprets recorded Plugin slots. A Host resolves
//! each winning Pack against its own current installation.

use std::collections::{BTreeMap, BTreeSet};

use runvil_harness::harness::{Record, RecordKind, make_recorder_error};
use runvil_types::{Error, PackId, ToolId};
use serde::Deserialize;
use serde_json::Value;

use super::Session;

#[derive(Deserialize)]
struct Binding {
    id: PackId,
    kind: String,
    plugin_slot: Option<usize>,
    available: bool,
}

impl Session {
    /// Winning Packs grouped by Plugin instance for answered calls and
    /// renders in the selected prefix. Includes siblings, failures and drops.
    /// An unanswered request at the cutoff is live work.
    ///
    /// # Errors
    /// Returns a recording failure for malformed bindings or requests.
    pub fn affected_pack_groups(&self) -> Result<Vec<Vec<PackId>>, Error> {
        let state = self.shared.state();
        if state.old.is_empty() {
            return Ok(Vec::new());
        }
        let saved = self
            .shared
            .manifest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        groups(
            &saved["packs"]["roster"],
            state.old.iter().map(|row| &row.record),
        )
    }
}

fn groups<'a>(
    roster: &Value,
    prefix: impl DoubleEndedIterator<Item = &'a Record>,
) -> Result<Vec<Vec<PackId>>, Error> {
    let mut owners = BTreeMap::new();
    for binding in Vec::<Binding>::deserialize(roster).map_err(make_recorder_error)? {
        if binding.available && binding.kind == "plugin" {
            let slot = binding
                .plugin_slot
                .ok_or_else(|| make_recorder_error("missing winning Plugin slot"))?;
            if owners.insert(binding.id, slot).is_some() {
                return Err(make_recorder_error("duplicate winning Pack"));
            }
        }
    }
    let mut answered = BTreeSet::new();
    let mut used = BTreeMap::<usize, Vec<PackId>>::new();
    let mut mark = |id: &PackId| {
        if let Some(&slot) = owners.get(id) {
            used.entry(slot).or_default();
        }
    };
    for record in prefix.rev() {
        let Some(id) = record.effect_id else { continue };
        match record.kind {
            RecordKind::Answer => {
                answered.insert(id);
                continue;
            }
            RecordKind::Effect if answered.remove(&id) => {}
            _ => continue,
        }
        if let Some(call) = record.payload.get("ToolCall") {
            let tool = call["tool"]
                .as_str()
                .ok_or_else(|| make_recorder_error("invalid recorded tool id"))?;
            mark(&ToolId::parse(tool)?.pack());
        } else if let Some(render) = record.payload.get("Render") {
            let sets = render["offered"]
                .as_array()
                .ok_or_else(|| make_recorder_error("invalid recorded render"))?;
            for set in sets {
                for key in ["static_set", "dynamic_set"] {
                    let tools = set[key]
                        .as_array()
                        .ok_or_else(|| make_recorder_error("invalid recorded offers"))?;
                    if !tools.is_empty() {
                        mark(&PackId::deserialize(&set["pack"]).map_err(make_recorder_error)?);
                    }
                }
            }
        }
    }
    for (id, slot) in owners {
        if let Some(group) = used.get_mut(&slot) {
            group.push(id);
        }
    }
    Ok(used.into_values().collect())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn row(kind: RecordKind, id: u64, payload: Value) -> Record {
        Record {
            task_id: "0".into(),
            task_seq: 1,
            kind,
            effect_id: Some(id),
            payload,
        }
    }

    #[test]
    fn calls_and_renders_restrict_only_their_plugins_not_names_or_live_requests() {
        let pack = |name| PackId::parse(name).unwrap();
        let owners = BTreeMap::from([
            (pack("counter"), 0),
            (pack("sibling"), 0),
            (pack("shape"), 1),
            (pack("unused"), 2),
            (pack("later"), 3),
        ]);
        let records = [
            row(
                RecordKind::Effect,
                1,
                json!({"ToolCall":{"tool":"counter/add","alias":"unused"}}),
            ),
            row(
                RecordKind::Effect,
                2,
                json!({"Render":{"offered":[
                    {"pack":"shape","static_set":[],"dynamic_set":["shape/get"]},
                    {"pack":"unused","static_set":[],"dynamic_set":[]}
                ]}}),
            ),
            row(RecordKind::Answer, 2, json!({"Render":[]})),
            row(RecordKind::Answer, 1, json!({"ToolCall":{"Ok":{}}})),
            row(
                RecordKind::Effect,
                3,
                json!({"Render":{"offered":[
                    {"pack":"later","static_set":["later/a"],"dynamic_set":[]}
                ]}}),
            ),
        ];
        let roster = Value::Array(owners.into_iter().map(|(id,slot)| json!({"id":id,"kind":"plugin","plugin_slot":slot,"available":true})).collect());
        assert_eq!(
            groups(&roster, records.iter()).unwrap(),
            vec![vec![pack("counter"), pack("sibling")], vec![pack("shape")]]
        );
    }
}
