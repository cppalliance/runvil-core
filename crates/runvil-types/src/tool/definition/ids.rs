//! Pack and tool identities share the same rules for a name segment.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Error, ToolDescriptor, make_invalid_id_error};

/// The Pack ids reserved for section tools (`adhoc`), discovery tools
/// (`dynamic`), and built-in help (`engine`), which no Pack of any vendor
/// may take.
///
/// They are strings because a [`PackId`] cannot be built in a const.
const RESERVED_PACK_IDS: &[&str] = &["adhoc", "dynamic", "engine"];

/// Returns whether this Pack ID is reserved for section tools, discovery
/// tools, or built-in help. A Pack from any vendor must use a different ID.
#[must_use]
pub fn is_reserved_pack_id(id: &PackId) -> bool {
    RESERVED_PACK_IDS.contains(&id.as_str())
}

/// Checks one segment of a slash-separated name.
///
/// # Errors
/// Returns the reason the segment is invalid if it is empty or contains
/// anything except lowercase ASCII letters, digits, `-`, `_`, and `.`.
pub fn validate_name_segment(segment: &str) -> Result<(), &'static str> {
    if segment.is_empty() {
        return Err("segments must not be empty");
    }
    for byte in segment.bytes() {
        if byte < 0x20 || byte == 0x7f {
            return Err("segments must not contain a control character");
        }
        if !matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.') {
            return Err("segments may contain only lowercase ASCII letters, digits, '-', '_', '.'");
        }
    }
    Ok(())
}

/// The short name of a Pack, a collection of tools or script helpers.
///
/// A Pack named `runvil/web` has the ID `web`. Use it to check which tools
/// belong to that Pack: every [`ToolId`] it supplies starts with `web/`.
/// Use one or more lowercase ASCII letters, digits, hyphens, underscores,
/// or periods. Parsing checks the spelling. The Engine separately reserves
/// `adhoc`, `dynamic`, and `engine` for its own use.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub struct PackId(Box<str>);

impl PackId {
    /// Parses a Pack identity, requiring exactly one segment.
    ///
    /// # Errors
    /// Returns an [`InvalidValue`](crate::ErrorCode::InvalidValue)
    /// error when the id has more than one segment, is empty or has an empty
    /// segment, a segment contains a control byte, or a segment contains any
    /// other character than a lowercase ASCII letter, a digit, `-`, `_`, or
    /// `.`.
    pub fn parse(name: &str) -> Result<PackId, Error> {
        PackId::validate(name)
            // lint-allow(flattened-error): validate returns &'static str with no source chain
            .map_err(|reason| make_invalid_id_error(format!("invalid Pack id: {reason}"), name))
    }

    /// Parses `name` as [`PackId::parse`] does, but returns only the reason
    /// it is invalid.
    fn validate(name: &str) -> Result<PackId, &'static str> {
        for segment in name.split('/') {
            validate_name_segment(segment)?;
        }
        if name.contains('/') {
            return Err("a Pack id is one segment, such as `web`, with no '/'");
        }
        Ok(PackId(name.into()))
    }

    /// Borrows the Pack's one-segment ID.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns whether `tool` belongs to this Pack.
    ///
    /// A tool belongs to a Pack when the tool id's first segment is the
    /// Pack's id, so `web/fetch` belongs to `web`. Every tool a Pack
    /// contributes belongs to it. The caller must check this when it
    /// assembles the run's catalog.
    #[must_use]
    pub fn contains(&self, tool: &ToolId) -> bool {
        tool.0[0] == self.as_str()
    }
}

impl FromStr for PackId {
    type Err = Error;

    fn from_str(name: &str) -> Result<PackId, Error> {
        PackId::parse(name)
    }
}

impl fmt::Display for PackId {
    /// The one-segment string form, such as `web`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for PackId {
    /// Serializes the id as its one-segment string.
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for PackId {
    /// Deserializes the id from its one-segment string and validates it
    /// the same way `PackId::parse` does. An invalid string, or any value
    /// that is not a string, such as a map or a number, fails
    /// deserialization with a message naming the one-segment form.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(PackIdVisitor)
    }
}

/// Deserializes a [`PackId`] from a string alone. It asks for any value,
/// not a string, because YAML would otherwise read a scalar such as `42` or
/// `true` as its text.
struct PackIdVisitor;

impl serde::de::Visitor<'_> for PackIdVisitor {
    type Value = PackId;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a Pack id, such as `web`")
    }

    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<PackId, E> {
        PackId::validate(text)
            // lint-allow(flattened-error): serde de::Error::custom takes a Display message
            .map_err(|reason| E::custom(format!("invalid Pack id `{text}`: {reason}")))
    }
}

/// The stable name a Harness uses to look up a tool, even when the model
/// calls it by a different name.
///
/// A tool ID has at least two `/`-separated segments. The first is the
/// [`PackId`]. Each segment follows the same spelling rules as a Pack ID.
/// For `github/issues/create`, [`pack`](Self::pack) gives `github` and
/// [`name`](Self::name) gives `create`. A [`ToolDescriptor`] keeps the
/// full path within the Pack, `issues/create`. IDs sort segment by segment.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub struct ToolId(Vec<String>);

impl ToolId {
    /// Parses a tool id of two or more segments (`pack/name`).
    ///
    /// # Errors
    /// Returns an [`InvalidValue`](crate::ErrorCode::InvalidValue)
    /// error when the id has fewer than two segments, is empty or has an
    /// empty segment, a segment contains a control byte, or a segment
    /// contains any other character outside the set of lowercase ASCII
    /// letters, digits, `-`, `_`, and `.`.
    pub fn parse(id: &str) -> Result<ToolId, Error> {
        let invalid =
            |reason: &str| make_invalid_id_error(format!("invalid tool id: {reason}"), id);
        let mut segments = Vec::new();
        for segment in id.split('/') {
            validate_name_segment(segment).map_err(invalid)?;
            segments.push(segment.to_owned());
        }
        if segments.len() < 2 {
            return Err(invalid(
                "a tool id has two or more segments, its Pack's name first, such as `web/fetch`",
            ));
        }
        Ok(ToolId(segments))
    }

    /// Returns the tool's name: the last segment, such as `fetch` in
    /// `web/fetch`.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.0[self.0.len() - 1]
    }

    /// Returns the id of the Pack that contributed this tool, or the
    /// `adhoc` or `dynamic` id of a tool the Engine holds.
    ///
    /// It is the tool id's first segment, validated when the tool id was
    /// parsed. This method reuses that validation and builds the
    /// [`PackId`] directly.
    #[must_use]
    pub fn pack(&self) -> PackId {
        PackId(self.0[0].as_str().into())
    }

    /// Parses the [`ToolId`] of `info` from its `pack` and `name`.
    ///
    /// # Errors
    /// Returns an [`InvalidValue`](crate::ErrorCode::InvalidValue)
    /// error when `info.pack` is `None` or contains `'/'`, or when
    /// `"<pack>/<name>"` is not a valid [`ToolId`].
    pub fn from_tool_info(info: &ToolDescriptor) -> Result<ToolId, Error> {
        let qualified = info.qualified_name();
        let Some(pack) = info.pack.as_deref() else {
            return Err(make_invalid_id_error(
                "invalid tool id: a tool in a Pack or catalog must set `pack`".to_owned(),
                &qualified,
            ));
        };
        if pack.contains('/') {
            return Err(make_invalid_id_error(
                "invalid tool id: `pack` is one segment, such as `web`, with no '/'".to_owned(),
                &qualified,
            ));
        }
        ToolId::parse(&qualified)
    }

    /// Builds a [`ToolDescriptor`] from this id, setting `pack` to its first
    /// segment and `name` to the remaining segment path.
    #[must_use]
    pub fn into_tool_info(
        self,
        description: impl Into<String>,
        input_schema: Value,
    ) -> ToolDescriptor {
        let mut segments = self.0;
        ToolDescriptor::new(segments[1..].join("/"), description, input_schema)
            .with_pack(segments.swap_remove(0))
    }
}

impl FromStr for ToolId {
    type Err = Error;

    fn from_str(id: &str) -> Result<ToolId, Error> {
        ToolId::parse(id)
    }
}

impl fmt::Display for ToolId {
    /// Formats the id in its canonical slash-separated form, such as
    /// `web/fetch`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (position, segment) in self.0.iter().enumerate() {
            if position > 0 {
                f.write_str("/")?;
            }
            f.write_str(segment)?;
        }
        Ok(())
    }
}

impl Serialize for ToolId {
    /// Serializes the id as a single slash-separated string.
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ToolId {
    /// Deserializes the id from its slash-separated string.
    ///
    /// The string is validated with the same rules as `ToolId::parse`. An
    /// invalid string is a deserialization error.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = <String as Deserialize>::deserialize(deserializer)?;
        ToolId::parse(&text).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{PackId, ToolId};
    use crate::ToolDescriptor;

    #[test]
    fn a_descriptor_needs_a_single_pack_segment_and_keeps_the_full_tool_path() {
        let ungrouped = ToolDescriptor::new("fetch", "Fetch.", json!({ "type": "object" }));
        assert!(
            ToolId::from_tool_info(&ungrouped).is_err(),
            "missing pack must be rejected"
        );
        let ungrouped_slash =
            ToolDescriptor::new("web/fetch", "Fetch.", json!({ "type": "object" }));
        assert!(
            ToolId::from_tool_info(&ungrouped_slash).is_err(),
            "missing pack must be rejected even when name contains a slash"
        );
        let slashed_pack = ToolDescriptor::new("fetch", "Fetch.", json!({ "type": "object" }))
            .with_pack("acme/web");
        assert!(
            ToolId::from_tool_info(&slashed_pack).is_err(),
            "slashed pack must be rejected"
        );
        let deep = ToolId::parse("github/issues/comments/create").expect("valid deep id");
        let deep_info = deep
            .clone()
            .into_tool_info("Comment.", json!({ "type": "object" }));
        assert_eq!(deep_info.pack(), Some("github"));
        assert_eq!(deep_info.name(), "issues/comments/create");
        assert_eq!(
            ToolId::from_tool_info(&deep_info).expect("round-trips"),
            deep
        );
    }

    const SEGMENT_COUNT: &str = "invalid tool id: a tool id has two or more segments, its Pack's name first, such as `web/fetch`";
    const EMPTY: &str = "invalid tool id: segments must not be empty";
    const CONTROL: &str = "invalid tool id: segments must not contain a control character";
    const CHARSET: &str =
        "invalid tool id: segments may contain only lowercase ASCII letters, digits, '-', '_', '.'";

    const VALID_TOOL_IDS: &[(&str, &str, &str)] = &[
        ("web/fetch", "web", "fetch"),
        ("web/search", "web", "search"),
        ("user-input/ask", "user-input", "ask"),
        ("github/issues/create", "github", "create"),
        ("github/issues/comments/create", "github", "create"),
        ("1pack/v1_2.tool", "1pack", "v1_2.tool"),
    ];

    const INVALID_TOOL_IDS: &[(&str, &str)] = &[
        ("web", SEGMENT_COUNT),
        ("web_fetch", SEGMENT_COUNT),
        ("", EMPTY),
        ("web//fetch", EMPTY),
        ("/web/fetch", EMPTY),
        ("web/fetch/", EMPTY),
        ("we\tb/fetch", CONTROL),
        ("web/fe\u{7f}tch", CONTROL),
        ("Web/fetch", CHARSET),
        ("web/Fetch", CHARSET),
        ("web@2/fetch", CHARSET),
        ("web/f\u{e9}tch", CHARSET),
    ];

    #[test]
    fn valid_tool_ids_parse_expose_pack_and_name_and_round_trip_on_the_wire() {
        for &(raw, pack, name) in VALID_TOOL_IDS {
            let id = ToolId::parse(raw).expect("a valid tool id");
            assert_eq!(id.pack(), PackId::parse(pack).expect("a valid Pack id"));
            assert_eq!(id.name(), name);
            assert_eq!(id.to_string(), raw);
            assert_eq!(
                raw.parse::<ToolId>().expect("FromStr agrees with parse"),
                id
            );
            let wire = serde_json::to_string(&id).unwrap();
            assert_eq!(wire, format!("\"{raw}\""));
            assert_eq!(serde_json::from_str::<ToolId>(&wire).unwrap(), id);
        }
    }

    #[test]
    fn invalid_tool_ids_are_rejected_by_parse_from_str_and_serde() {
        for &(raw, expected_message) in INVALID_TOOL_IDS {
            let error = ToolId::parse(raw).expect_err("the input must be rejected");
            assert_eq!(error.to_string(), expected_message, "{raw:?}");
            assert_eq!(
                raw.parse::<ToolId>()
                    .expect_err("FromStr agrees with parse"),
                error,
                "{raw:?}"
            );
            let quoted = serde_json::to_string(raw).expect("a string serializes");
            assert!(
                serde_json::from_str::<ToolId>(&quoted).is_err(),
                "{raw:?} must fail serde deserialization"
            );
        }
    }

    #[test]
    fn tool_ids_compare_segments_instead_of_the_joined_string() {
        for (first, second) in [
            ("web/fetch", "web-2/fetch"),
            ("web/a/b", "web/a-b"),
            ("web/a", "web/a/b"),
        ] {
            assert!(ToolId::parse(first).unwrap() < ToolId::parse(second).unwrap());
        }
    }

    const PACK_SEGMENT_COUNT: &str =
        "invalid Pack id: a Pack id is one segment, such as `web`, with no '/'";
    const PACK_EMPTY: &str = "invalid Pack id: segments must not be empty";
    const PACK_CONTROL: &str = "invalid Pack id: segments must not contain a control character";
    const PACK_CHARSET: &str =
        "invalid Pack id: segments may contain only lowercase ASCII letters, digits, '-', '_', '.'";

    const INVALID_PACK_IDS: &[(&str, &str)] = &[
        ("a/b", PACK_SEGMENT_COUNT),
        ("runvil/web", PACK_SEGMENT_COUNT),
        ("web/fetch", PACK_SEGMENT_COUNT),
        ("web/", PACK_EMPTY),
        ("web/Fetch", PACK_CHARSET),
        ("", PACK_EMPTY),
        ("Web", PACK_CHARSET),
        ("web@2", PACK_CHARSET),
        ("w\u{e9}b", PACK_CHARSET),
        ("we\tb", PACK_CONTROL),
    ];

    #[test]
    fn pack_id_parses_one_segment_and_rejects_invalid_inputs() {
        for raw in ["web", "user-input", "subagents", "1pack", "my-pack_v1.2"] {
            let id = PackId::parse(raw).expect("one segment parses");
            assert_eq!(id.as_str(), raw);
            assert_eq!(id.to_string(), raw);
            assert_eq!(raw.parse::<PackId>().expect("one segment parses"), id);
        }

        for &(raw, expected_message) in INVALID_PACK_IDS {
            let error = PackId::parse(raw).expect_err("invalid Pack id");
            assert_eq!(error.to_string(), expected_message, "{raw:?}");
            assert_eq!(error.code, crate::ErrorCode::InvalidValue);
            assert_eq!(error.facts[&crate::ErrorFact::Name], raw);
            assert!(serde_json::from_value::<PackId>(json!(raw)).is_err());
            assert_eq!(
                raw.parse::<PackId>()
                    .expect_err("FromStr agrees with parse"),
                error,
                "{raw:?}"
            );
        }
    }

    #[test]
    fn pack_id_contains_exactly_the_tools_whose_first_segment_it_is() {
        let web = PackId::parse("web").expect("a static valid id");
        let fetch = ToolId::parse("web/fetch").expect("a static valid id");
        assert!(web.contains(&fetch));
        let deep = ToolId::parse("web/fetch/raw").expect("a static valid id");
        assert!(
            web.contains(&deep),
            "every segment past the first is the Pack's own"
        );
        let stray = ToolId::parse("other/web").expect("a static valid id");
        assert!(
            !web.contains(&stray),
            "only the first segment names the Pack"
        );
        // Containment is by identity, not by prefix text: a Pack whose name
        // merely extends this one is not contained.
        let extended = ToolId::parse("web2/fetch").expect("a static valid id");
        assert!(!web.contains(&extended));
    }

    #[test]
    fn pack_id_serializes_as_its_string_form() {
        let id = PackId::parse("user-input").expect("a static valid id");
        let wire = serde_json::to_string(&id).unwrap();
        assert_eq!(wire, r#""user-input""#);
        assert_eq!(serde_json::from_str::<PackId>(&wire).unwrap(), id);
        for value in ["42", "true", "null", "{}"] {
            assert!(serde_json::from_str::<PackId>(value).is_err());
        }
        assert!(
            serde_json::from_str::<PackId>("\"runvil/user-input\"").is_err(),
            "a 2-segment string is never a Pack id"
        );
    }

    #[test]
    fn exactly_adhoc_dynamic_and_engine_are_reserved_and_each_is_a_valid_pack_id() {
        assert_eq!(super::RESERVED_PACK_IDS, ["adhoc", "dynamic", "engine"]);
        for reserved in super::RESERVED_PACK_IDS {
            let id = PackId::parse(reserved).expect("a reserved id is a valid Pack id");
            assert!(super::is_reserved_pack_id(&id), "{reserved}");
        }
        let search = ToolId::parse("dynamic/search").expect("a static valid id");
        assert!(
            super::is_reserved_pack_id(&search.pack()),
            "a tool's Pack id is reserved as a parsed one is"
        );
        for free in ["web", "subagents", "adhoc2", "dynamics", "dyn", "x-adhoc"] {
            let id = PackId::parse(free).expect("a static valid id");
            assert!(!super::is_reserved_pack_id(&id), "{free} is not reserved");
        }
    }
}
