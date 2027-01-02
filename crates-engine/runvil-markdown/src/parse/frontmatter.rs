//! The frontmatter that may open a text.

use std::fmt;

use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value as Json};

use super::BLANK;

/// Maximum JSON values a frontmatter YAML decode may materialize, stopping
/// YAML alias expansion bombs on untrusted external Markdown.
const MAX_NODES: usize = 65_536;

/// Maximum decoded string bytes a frontmatter YAML decode may materialize.
const MAX_STRING_BYTES: usize = 4 * 1024 * 1024;

/// Maximum container nesting depth a frontmatter YAML decode accepts,
/// matching `serde_json` and Lua `json.encode` limits.
const MAX_DEPTH: usize = 127;

/// The frontmatter split off the front of a text.
pub(super) struct Opening {
    /// The YAML mapping, as a JSON object.
    pub(super) data: Json,
    /// The lines the frontmatter takes: both delimiters, the lines
    /// between them, and the blank lines after.
    pub(super) lines: usize,
    /// The byte the rest of the text starts at: its first line that is
    /// not blank, or the end of the text.
    pub(super) end: usize,
}

/// Splits the frontmatter off the front of `text`, whose line endings are
/// all `\n`.
///
/// There is frontmatter only when the first line is `---`, a later line is
/// `---`, and the lines between are a YAML mapping within the decode
/// budgets. The delimiter rule is the prompt parser's: the opening line may
/// have spaces on either side of its dashes, and the closing line only
/// after them. In every other case the text has no frontmatter and its
/// first lines are ordinary Markdown.
///
/// The frontmatter takes the blank lines after its closing delimiter, as
/// every block takes the blank lines after it.
pub(super) fn split(text: &str) -> Option<Opening> {
    let mut rest = text.split_inclusive('\n');
    let first = rest.next()?;
    if first.trim() != "---" {
        return None;
    }
    let yaml_start = first.len();
    let mut end = yaml_start;
    let mut lines = 1;
    while let Some(line) = rest.next() {
        let line_start = end;
        end += line.len();
        lines += 1;
        if line.trim_end() == "---" {
            let data = decode_yaml(&text[yaml_start..line_start])?;
            for blank in rest.take_while(|line| line.trim_matches(BLANK).is_empty()) {
                end += blank.len();
                lines += 1;
            }
            return Some(Opening { data, lines, end });
        }
    }
    None
}

fn decode_yaml(yaml: &str) -> Option<Json> {
    let options = serde_saphyr::options! {
        duplicate_keys: serde_saphyr::DuplicateKeyPolicy::PassThrough,
        merge_keys: serde_saphyr::MergeKeyPolicy::AsOrdinary,
        non_finite_float_policy: serde_saphyr::NonFiniteFloatPolicy::PassThrough,
        strict_booleans: true,
        allow_numeric_underscores: false,
        lowercase_radix_prefixes_only: true,
        null_as_string: true,
        leading_zero_numbers_as_strings: true,
    };
    serde_saphyr::from_str_with_options::<Document>(yaml, options)
        .ok()
        .map(|doc| doc.0)
}

struct Document(Json);

impl<'de> serde::Deserialize<'de> for Document {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        BoundedRoot {
            budget: &mut Budget::default(),
        }
        .deserialize(deserializer)
        .map(Self)
    }
}

/// Root YAML seed and visitor that rejects non-mapping values on the first
/// YAML event without materializing scalars or sequences into JSON.
struct BoundedRoot<'a> {
    budget: &'a mut Budget,
}

impl<'de> DeserializeSeed<'de> for BoundedRoot<'_> {
    type Value = Json;

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<Json, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for BoundedRoot<'_> {
    type Value = Json;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a YAML mapping")
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Json, A::Error> {
        BoundedValue {
            budget: self.budget,
            depth: 0,
        }
        .visit_map(map)
    }
}

#[derive(Default)]
struct Budget {
    nodes: usize,
    bytes: usize,
}

impl Budget {
    fn charge_node<E: de::Error>(&mut self) -> Result<(), E> {
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            return Err(E::custom("frontmatter exceeds node budget"));
        }
        Ok(())
    }

    fn charge_bytes<E: de::Error>(&mut self, len: usize) -> Result<(), E> {
        self.bytes = self.bytes.saturating_add(len);
        if self.bytes > MAX_STRING_BYTES {
            return Err(E::custom("frontmatter exceeds string byte budget"));
        }
        Ok(())
    }
}

struct BoundedKey<'a> {
    budget: &'a mut Budget,
}

impl<'de> DeserializeSeed<'de> for BoundedKey<'_> {
    type Value = String;

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<String, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl Visitor<'_> for BoundedKey<'_> {
    type Value = String;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a YAML mapping key")
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<String, E> {
        self.budget.charge_bytes(value.len())?;
        Ok(value.to_owned())
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<String, E> {
        self.budget.charge_bytes(value.len())?;
        Ok(value)
    }
}

struct BoundedValue<'a> {
    budget: &'a mut Budget,
    depth: usize,
}

impl<'de> DeserializeSeed<'de> for BoundedValue<'_> {
    type Value = Json;

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<Json, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for BoundedValue<'_> {
    type Value = Json;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any YAML value")
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Json, E> {
        self.budget.charge_node()?;
        Ok(Json::Bool(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Json, E> {
        self.budget.charge_node()?;
        Ok(Json::Number(value.into()))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Json, E> {
        self.budget.charge_node()?;
        Ok(Json::Number(value.into()))
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "JSON numbers wider than 64 bits degrade to f64 instead of erasing frontmatter"
    )]
    fn visit_i128<E: de::Error>(self, value: i128) -> Result<Json, E> {
        self.budget.charge_node()?;
        Ok(Number::from_f64(value as f64).map_or(Json::Null, Json::Number))
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "JSON numbers wider than 64 bits degrade to f64 instead of erasing frontmatter"
    )]
    fn visit_u128<E: de::Error>(self, value: u128) -> Result<Json, E> {
        self.budget.charge_node()?;
        Ok(Number::from_f64(value as f64).map_or(Json::Null, Json::Number))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Json, E> {
        self.budget.charge_node()?;
        Ok(Number::from_f64(value).map_or(Json::Null, Json::Number))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Json, E> {
        self.budget.charge_node()?;
        self.budget.charge_bytes(value.len())?;
        Ok(Json::String(value.to_owned()))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Json, E> {
        self.budget.charge_node()?;
        self.budget.charge_bytes(value.len())?;
        Ok(Json::String(value))
    }

    fn visit_none<E: de::Error>(self) -> Result<Json, E> {
        self.budget.charge_node()?;
        Ok(Json::Null)
    }

    fn visit_unit<E: de::Error>(self) -> Result<Json, E> {
        self.budget.charge_node()?;
        Ok(Json::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Json, A::Error> {
        if self.depth >= MAX_DEPTH {
            return Err(de::Error::custom("frontmatter exceeds depth limit"));
        }
        self.budget.charge_node()?;
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(BoundedValue {
            budget: self.budget,
            depth: self.depth + 1,
        })? {
            items.push(item);
        }
        Ok(Json::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Json, A::Error> {
        if self.depth >= MAX_DEPTH {
            return Err(de::Error::custom("frontmatter exceeds depth limit"));
        }
        self.budget.charge_node()?;
        let mut entries = Map::new();
        while let Some(key) = map.next_key_seed(BoundedKey {
            budget: self.budget,
        })? {
            let value = map.next_value_seed(BoundedValue {
                budget: self.budget,
                depth: self.depth + 1,
            })?;
            entries.insert(key, value);
        }
        Ok(Json::Object(entries))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::split;

    #[test]
    fn a_mapping_between_two_delimiters_is_split_off_with_its_lines_counted() {
        let text = "---\ntitle: Notes\ntags: [a, b]\n---\nBody.\n";
        let opening = split(text).unwrap();
        assert_eq!(opening.data, json!({"title": "Notes", "tags": ["a", "b"]}));
        assert_eq!(opening.lines, 4);
        assert_eq!(&text[opening.end..], "Body.\n");
    }

    #[test]
    fn the_blank_lines_after_the_closing_delimiter_are_split_off_with_it() {
        let text = "---\na: 1\n---\n\n \t\n  Body.\n\nMore.\n";
        let opening = split(text).unwrap();
        assert_eq!(opening.lines, 5);
        // The first line that is not blank keeps its indentation.
        assert_eq!(&text[opening.end..], "  Body.\n\nMore.\n");
        // Blank lines alone after the delimiter are all taken, with or
        // without a final line ending.
        for text in ["---\na: 1\n---\n\n\n", "---\na: 1\n---\n\n  "] {
            let opening = split(text).unwrap();
            assert_eq!((opening.lines, opening.end), (5, text.len()), "{text:?}");
        }
    }

    #[test]
    fn the_delimiters_follow_the_prompt_parsers_rule() {
        // Spaces may sit on either side of the opening dashes, and only
        // after the closing ones: an indented `---` is YAML text.
        assert!(split("  ---  \na: 1\n---  \n").is_some());
        assert!(split("---\na: 1\n ---\n").is_none());
        assert!(split("---\na: |\n  x\n  ---\n---\n").is_some());
        // The closing delimiter may be the last line, with no line ending.
        let opening = split("---\na: 1\n---").unwrap();
        assert_eq!((opening.lines, opening.end), (3, 12));
    }

    #[test]
    fn text_without_both_delimiters_or_without_a_mapping_has_no_frontmatter() {
        for text in [
            "",
            "# Title\n",
            "\n---\na: 1\n---\n",
            "---\na: 1\n",
            "---\n---\n",
            "---\njust words\n---\n",
            "---\n- a\n- b\n---\n",
            "---\na: [1\n---\n",
        ] {
            assert!(split(text).is_none(), "{text:?}");
        }
    }

    #[test]
    fn yaml_values_read_as_json() {
        let data = |yaml: &str| split(&format!("---\n{yaml}\n---\n")).unwrap().data;
        // A key that is not a string reads as its text.
        assert_eq!(data("1: a\ntrue: b"), json!({"1": "a", "true": "b"}));
        // A number JSON cannot hold is null, and a date is a string.
        assert_eq!(
            data("a: .inf\nb: .nan\nc: 2026-11-11\nd: ~"),
            json!({"a": null, "b": null, "c": "2026-11-11", "d": null})
        );
        // A repeated key keeps its last value.
        assert_eq!(data("a: 1\na: 2"), json!({"a": 2}));
        assert_eq!(
            data("a: [yes, on, 012, 'true', true]"),
            json!({"a":["yes","on","012","true",true]})
        );
        assert_eq!(
            data("a: {b: [1, 2.5, x]}"),
            json!({"a": {"b": [1, 2.5, "x"]}})
        );
    }

    #[test]
    fn yaml_alias_expansion_past_the_node_budget_is_dropped() {
        let anchor = vec!["0"; 500].join(", ");
        let aliases = vec!["*a"; 500].join(", ");
        let doc = format!("---\na: &a [{anchor}]\nb: [{aliases}]\n---\nBody.\n");
        assert!(
            split(&doc).is_none(),
            "alias expansion past the node budget must be dropped as plain Markdown"
        );
    }

    #[test]
    fn integers_wider_than_64_bits_keep_the_frontmatter() {
        let doc = "---\nid: 108176814619778619437\nneg: -108176814619778619437\n---\nBody.\n";
        let opening = split(doc).expect("128-bit integer must not drop frontmatter");
        assert!(opening.data["id"].is_f64(), "u128 reads as float");
        assert!(opening.data["neg"].is_f64(), "i128 reads as float");
    }
}
