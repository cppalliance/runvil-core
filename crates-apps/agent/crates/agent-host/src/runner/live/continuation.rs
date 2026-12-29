//! A replayed answer skips the Plugin's implementation. A fresh instance
//! cannot be assumed to contain the state that implementation would have built.

use super::ExecEnv;
use runvil_harness::harness::make_recorder_error;
use runvil_types::{Error, ErrorCode, ErrorFact, PackId, with_fact};
use std::collections::BTreeMap;

/// All winning Packs of each affected Plugin, including siblings which did
/// not themselves receive a request. Slots identify instances, not names.
#[derive(Default)]
pub(super) struct Continuation {
    blocked: BTreeMap<PackId, String>,
}

impl Continuation {
    pub(super) fn for_run(env: &ExecEnv) -> Result<Self, Error> {
        let approved = &env.assets.plugins;
        let session = env
            .jstate
            .session
            .as_ref()
            .ok_or_else(|| make_recorder_error("missing Plugin replay history"))?;
        let rag = PackId::parse("rag")?;
        let mut blocked = BTreeMap::new();
        for group in session.affected_pack_groups()? {
            for id in group {
                let (slot, plugin) = approved
                    .set
                    .pack_plugin(id.as_str())
                    .ok_or_else(|| make_recorder_error("missing winning Plugin"))?;
                let restored = id == rag && super::super::rag::restores(&approved.set, slot);
                if !restored && !approved.stateless_slots.contains(&slot) {
                    blocked.insert(id, plugin.name().to_owned());
                }
            }
        }
        Ok(Self { blocked })
    }

    pub(super) fn check(&self, packs: &[PackId]) -> Result<(), Error> {
        // Validate the entire render batch before invoking its first Pack.
        let Some((pack, plugin)) = packs.iter().find_map(|id| self.blocked.get_key_value(id))
        else {
            return Ok(());
        };
        let message = format!(
            "cannot continue Pack `{pack}`: replay skipped work by Plugin `{plugin}` and its private state cannot be reconstructed"
        );
        Err(with_fact(
            Error::from_text(ErrorCode::ToolBackend, message),
            ErrorFact::Reason,
            "replay_plugin_state",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn checks_the_entire_render_batch() {
        let pack = |name| PackId::parse(name).unwrap();
        let guard = Continuation {
            blocked: ["counter", "sibling", "shape"]
                .map(|name| (pack(name), "same-name".into()))
                .into(),
        };
        for id in ["counter", "sibling", "shape"] {
            let error = guard.check(&[pack("unused"), pack(id)]).unwrap_err();
            assert_eq!(error.facts[&ErrorFact::Reason], "replay_plugin_state");
        }
        guard
            .check(&["unused", "later", "std", "user"].map(pack))
            .unwrap();
    }
}
