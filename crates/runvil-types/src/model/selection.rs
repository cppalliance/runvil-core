//! Model roles, structured selection targets, and broker choices for a run.

use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize};

use crate::{Error, ErrorCode, ModelBindingOptions, ModelId};

/// Returns whether `name` follows the lowercase model role grammar
/// `[a-z][a-z0-9_-]{0,63}`: 1 to 64 ASCII bytes, a lowercase letter first,
/// then lowercase ASCII letters, digits, `_`, or `-`.
fn is_model_role(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes[1..].iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        })
}

/// A validated lowercase model role or declared job name (`[a-z][a-z0-9_-]{0,63}`).
///
/// Prompts declare job names under `models:` (for example `writer`, `judge`,
/// or `editor`), and operators bind each name to a deployment. The special
/// name [`Self::DEFAULT`] (`"default"`) identifies the run's initial model.
///
/// # Examples
/// ```text
/// use runvil_types::ModelRole;
///
/// let writer = ModelRole::new("writer")?;
/// assert_eq!(writer.as_str(), "writer");
/// assert!(!writer.is_default());
/// assert!(ModelRole::default_role().is_default());
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct ModelRole(String);

impl ModelRole {
    /// The canonical name of the run's default model role.
    pub const DEFAULT: &str = "default";

    /// Validates `name` against `[a-z][a-z0-9_-]{0,63}` and wraps it as a
    /// [`ModelRole`].
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidValue`] if `name` is empty, longer than
    /// 64 bytes, starts with a non-lowercase-ASCII character, or contains
    /// characters outside `a-z`, `0-9`, `_`, and `-`.
    ///
    /// # Examples
    /// ```text
    /// use runvil_types::ModelRole;
    ///
    /// assert!(ModelRole::new("judge_1").is_ok());
    /// assert!(ModelRole::new("Judge").is_err());
    /// ```
    pub fn new(name: impl Into<String>) -> Result<Self, Error> {
        let name = name.into();
        if is_model_role(&name) {
            Ok(Self(name))
        } else {
            Err(Error::from_text(
                ErrorCode::InvalidValue,
                format!(
                    "invalid model role `{name}`: expected 1 to 64 lowercase ASCII characters matching [a-z][a-z0-9_-]{{0,63}}"
                ),
            ))
        }
    }

    /// Returns the built-in `"default"` role.
    ///
    /// # Examples
    /// ```text
    /// use runvil_types::ModelRole;
    ///
    /// assert_eq!(ModelRole::default_role().as_str(), "default");
    /// ```
    #[must_use]
    pub fn default_role() -> Self {
        Self(String::from(Self::DEFAULT))
    }

    /// Returns the validated lowercase role name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns `true` when this role is [`Self::DEFAULT`].
    #[must_use]
    pub fn is_default(&self) -> bool {
        self.0 == Self::DEFAULT
    }
}

impl fmt::Display for ModelRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for ModelRole {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for ModelRole {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl FromStr for ModelRole {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl TryFrom<String> for ModelRole {
    type Error = Error;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl TryFrom<&str> for ModelRole {
    type Error = Error;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl<'de> Deserialize<'de> for ModelRole {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        if is_model_role(&raw) {
            Ok(Self(raw))
        } else {
            Err(serde::de::Error::custom(format!(
                "invalid model role `{raw}`: expected 1 to 64 lowercase ASCII characters matching [a-z][a-z0-9_-]{{0,63}}"
            )))
        }
    }
}

#[cfg(feature = "schema")]
impl schemars::JsonSchema for ModelRole {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("ModelRole")
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "pattern": "^[a-z][a-z0-9_-]{0,63}$"
        })
    }
}

/// Structured selection identity carried by a [`ModelBinding`](crate::ModelBinding).
///
/// Replaces `alias` string-sniffing across Engine, Harness, and Journal:
/// a [`Self::Role`] target follows its active role assignment across catalog
/// switches and forks, while a [`Self::Catalog`] target stays pinned to its
/// exact [`ModelId`].
///
/// # Examples
/// ```text
/// use runvil_types::{ModelId, ModelRole, ModelTarget};
///
/// let role_target = ModelTarget::role(ModelRole::new("writer")?);
/// assert!(role_target.is_role());
/// assert_eq!(role_target.to_alias(), "writer");
///
/// let catalog_target = ModelTarget::catalog(ModelId::new("openai", "gpt-5")?);
/// assert!(!catalog_target.is_role());
/// assert_eq!(catalog_target.to_alias(), "openai/gpt-5");
/// ```
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ModelTarget {
    /// A declared job name or `"default"`, following its active binding across
    /// catalog switches and forks.
    Role {
        /// The declared job name or `"default"`.
        role: ModelRole,
    },
    /// A specific deployment picked from `models.available()`, pinned to its
    /// exact [`ModelId`] across catalog switches and forks.
    Catalog {
        /// The pinned deployment identity.
        id: ModelId,
    },
}

impl ModelTarget {
    /// Constructs a [`Self::Role`] target.
    #[must_use]
    pub fn role(role: ModelRole) -> Self {
        Self::Role { role }
    }

    /// Constructs a [`Self::Catalog`] target.
    #[must_use]
    pub fn catalog(id: ModelId) -> Self {
        Self::Catalog { id }
    }

    /// Returns `true` when this target refers to a declared or default role.
    #[must_use]
    pub fn is_role(&self) -> bool {
        matches!(self, Self::Role { .. })
    }

    /// Returns the role name if this target is [`Self::Role`].
    #[must_use]
    pub fn as_role(&self) -> Option<&ModelRole> {
        match self {
            Self::Role { role } => Some(role),
            Self::Catalog { .. } => None,
        }
    }

    /// Returns the pinned [`ModelId`] if this target is [`Self::Catalog`].
    #[must_use]
    pub fn as_catalog(&self) -> Option<&ModelId> {
        match self {
            Self::Catalog { id } => Some(id),
            Self::Role { .. } => None,
        }
    }

    /// Formats the human-facing alias (`<role>` or `<server>/<name>`).
    #[must_use]
    pub fn to_alias(&self) -> String {
        match self {
            Self::Role { role } => role.as_str().to_owned(),
            Self::Catalog { id } => format!("{}/{}", id.server(), id.name()),
        }
    }
}

/// The model IDs a broker suggests when the Harness sets up a run.
///
/// Use `role_models` for choices tied to specific declared roles or
/// `"default"`. The Harness takes `"default"` from `role_models` first and
/// then `selected_model`. When both are unset, `"default"` stays unbound and
/// implicit model calls fail with
/// [`ErrorCode::ModelRequired`](crate::ErrorCode::ModelRequired). An explicit
/// choice must exist in the catalog. Declared non-default roles resolve only
/// from their own assignment or their declared `fallback` chain.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default, deny_unknown_fields)]
pub struct ModelSelection {
    /// The model to use when `role_models` omits `"default"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_model: Option<ModelId>,
    /// An exact model identity for each role the broker binds.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub role_models: BTreeMap<ModelRole, ModelId>,
    /// Caller-supplied invocation defaults per bound role, applied before Lua overrides.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub role_options: BTreeMap<ModelRole, ModelBindingOptions>,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn valid_lowercase_role_names_parse_and_round_trip() {
        let len_64 = "a".repeat(64);
        for name in ["a", "default", "writer", "judge_1", "editor-v2", &len_64] {
            let role = ModelRole::new(name).expect("valid model role");
            assert_eq!(role.as_str(), name);
            assert_eq!(role.to_string(), name);
            assert_eq!(name.parse::<ModelRole>().expect("FromStr parses"), role);
            let encoded = serde_json::to_string(&role).expect("role serializes");
            assert_eq!(encoded, format!("\"{name}\""));
            let decoded: ModelRole = serde_json::from_str(&encoded).expect("role deserializes");
            assert_eq!(decoded, role);
        }
        assert!(ModelRole::default_role().is_default());
        assert!(!ModelRole::new("writer").expect("valid").is_default());
    }

    #[test]
    fn invalid_role_names_are_rejected_by_new_and_serde() {
        let len_65 = "a".repeat(65);
        for bad in [
            "", "Default", "WRITER", "1writer", "_writer", "-writer", "writer/1", "writer.1",
            "writer 1", "\u{e9}", &len_65,
        ] {
            let err = ModelRole::new(bad).expect_err("invalid role must fail");
            assert_eq!(err.code, ErrorCode::InvalidValue, "bad role {bad:?}");
            assert!(
                serde_json::from_str::<ModelRole>(&format!("\"{bad}\"")).is_err(),
                "serde must reject {bad:?}"
            );
        }
    }

    #[test]
    fn role_supports_str_borrow_lookup_and_lexicographic_order() {
        let mut map = BTreeMap::new();
        map.insert(ModelRole::new("writer").expect("valid"), 1);
        map.insert(ModelRole::new("default").expect("valid"), 2);
        map.insert(ModelRole::new("editor").expect("valid"), 3);
        assert_eq!(map.get("default"), Some(&2));
        assert_eq!(map.get("writer"), Some(&1));
        assert_eq!(map.get("missing"), None);
        let keys: Vec<&str> = map.keys().map(ModelRole::as_str).collect();
        assert_eq!(keys, ["default", "editor", "writer"]);
    }

    #[test]
    fn model_target_serializes_with_explicit_kind_tag() {
        let role = ModelTarget::role(ModelRole::new("judge").expect("valid"));
        let role_json = serde_json::to_value(&role).expect("role target serializes");
        assert_eq!(
            role_json,
            serde_json::json!({"kind": "role", "role": "judge"})
        );
        assert_eq!(
            serde_json::from_value::<ModelTarget>(role_json).expect("role target deserializes"),
            role
        );
        assert_eq!(role.to_alias(), "judge");
        assert_eq!(role.as_role().map(ModelRole::as_str), Some("judge"));
        assert!(role.as_catalog().is_none());

        let id = ModelId::new("openai", "gpt-5").expect("valid id");
        let catalog = ModelTarget::catalog(id.clone());
        let catalog_json = serde_json::to_value(&catalog).expect("catalog target serializes");
        assert_eq!(
            catalog_json,
            serde_json::json!({"kind": "catalog", "id": {"server": "openai", "name": "gpt-5"}})
        );
        assert_eq!(
            serde_json::from_value::<ModelTarget>(catalog_json)
                .expect("catalog target deserializes"),
            catalog
        );
        assert_eq!(catalog.to_alias(), "openai/gpt-5");
        assert_eq!(catalog.as_catalog(), Some(&id));
        assert!(catalog.as_role().is_none());
    }
}
