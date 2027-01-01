//! Model roles and the broker's choices for a run.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::ModelId;

/// A name a prompt uses to ask for a model suited to a task.
///
/// Map each role to a model when setting up a run. For example, `strong` can
/// select a model for difficult reasoning. A role without its own selection
/// uses the `default` model. [`Self::ALL`] lists all five roles in a fixed
/// order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "kebab-case")]
pub enum ModelRole {
    /// The model every other role falls back to.
    Default,
    /// The most capable tier, for hard reasoning.
    Strong,
    /// A compact tier, for light work.
    Small,
    /// The lowest-latency tier.
    Fast,
    /// The tier for open-ended writing.
    Creative,
}

impl ModelRole {
    /// Every role, in declaration order.
    pub const ALL: [ModelRole; 5] = [
        ModelRole::Default,
        ModelRole::Strong,
        ModelRole::Small,
        ModelRole::Fast,
        ModelRole::Creative,
    ];

    /// Returns the role's lowercase name, the text a prompt writes.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            ModelRole::Default => "default",
            ModelRole::Strong => "strong",
            ModelRole::Small => "small",
            ModelRole::Fast => "fast",
            ModelRole::Creative => "creative",
        }
    }
}

/// The model IDs a broker suggests when the Harness sets up a run.
///
/// Use `role_models` for choices tied to specific roles. The Harness takes the
/// default from the `default` role first and then `selected_model`. When both
/// are unset, `default` stays unbound and implicit model calls fail with
/// [`ErrorCode::ModelRequired`](crate::ErrorCode::ModelRequired). An explicit
/// choice must exist in the catalog. Other roles fall back to `default` when
/// bound unless you supply their own IDs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default, deny_unknown_fields)]
pub struct ModelSelection {
    /// The model to use when `role_models` omits the default role.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_model: Option<ModelId>,
    /// An exact model identity for each role the broker binds.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub role_models: BTreeMap<ModelRole, ModelId>,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn each_model_role_name_deserializes_to_its_variant() {
        let cases = [
            ("default", ModelRole::Default),
            ("strong", ModelRole::Strong),
            ("small", ModelRole::Small),
            ("fast", ModelRole::Fast),
            ("creative", ModelRole::Creative),
        ];
        for (name, expected) in cases {
            let role: ModelRole = serde_json::from_str(&format!("\"{name}\""))
                .expect("a model role name deserializes");
            assert_eq!(role, expected, "model_role name {name}");
        }
    }

    #[test]
    fn model_role_all_lists_the_five_roles_in_order_and_round_trips_through_as_str() {
        assert_eq!(
            ModelRole::ALL,
            [
                ModelRole::Default,
                ModelRole::Strong,
                ModelRole::Small,
                ModelRole::Fast,
                ModelRole::Creative,
            ]
        );
        for role in ModelRole::ALL {
            let back: ModelRole = serde_json::from_str(&format!("\"{}\"", role.as_str()))
                .expect("a model_role as_str text deserializes");
            assert_eq!(back, role);
        }
    }

    #[test]
    fn an_unknown_model_role_name_fails_and_the_error_names_all_five_roles() {
        let err = serde_json::from_str::<ModelRole>("\"reviewer\"")
            .expect_err("an unknown model_role name must be rejected")
            .to_string();
        for name in ["default", "strong", "small", "fast", "creative"] {
            assert!(err.contains(name), "model_role error {err:?} omits {name}");
        }
    }

    #[test]
    fn a_model_role_works_as_a_btree_map_key_ordered_like_all() {
        let map: BTreeMap<ModelRole, usize> = ModelRole::ALL
            .iter()
            .rev()
            .enumerate()
            .map(|(index, role)| (*role, index))
            .collect();
        let keys: Vec<ModelRole> = map.keys().copied().collect();
        assert_eq!(keys, ModelRole::ALL, "model_role keys follow the ALL order");
    }
}
