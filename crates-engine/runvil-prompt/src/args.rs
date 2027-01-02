//! Parses the `args` frontmatter key and checks caller arguments against it.
//!
//! A declaration is a tree of nodes. Every node has a `type`, one of
//! `string`, `boolean`, `integer`, `number`, `array`, and `object`, and the
//! root is an `object`. The other keywords are `description` on any node,
//! `default` on a field's node, `enum` on a `string` or an `integer`,
//! `items` on an `array`, and `properties`, `required`, and
//! `additionalProperties` on an `object`. Any other keyword, a keyword on a
//! type it does not apply to, and a keyword written twice fail the parse,
//! so a misspelled keyword is never read as an ignored one. An object takes
//! only the fields its `properties` declare, unless it says
//! `additionalProperties: true`.
//!
//! The parse is a streaming walk, so a refusal keeps the YAML path and the
//! position of the keyword or node it is about. A prompt with no `args:`
//! key gets the default declaration: one optional string named `text`. The
//! run's first step checks the caller's arguments against the declaration
//! ([`accept`] and [`accept_value`]).

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::marker::PhantomData;

use runvil_types::{Error, ErrorCode, ErrorFact, ModelRole, is_alias};
use serde::de::{self, DeserializeSeed, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value as Json};

// Keep non-JSON inputs until validation can name the offending argument.
#[derive(Clone)]
enum Yaml {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    NonFinite,
    String(String),
    Sequence(Vec<Self>),
    Mapping(Vec<(Self, Self)>),
    Tagged,
}

impl<'de> Deserialize<'de> for Yaml {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let serde_saphyr::Tagged(value, tag) = serde_saphyr::Tagged::<Untagged>::deserialize(d)?;
        Ok(if tag.is_some() { Self::Tagged } else { value.0 })
    }
}

struct Untagged(Yaml);

impl<'de> Deserialize<'de> for Untagged {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(YamlVisitor).map(Self)
    }
}

struct YamlVisitor;

impl<'de> Visitor<'de> for YamlVisitor {
    type Value = Yaml;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("an argument value")
    }
    fn visit_unit<E>(self) -> Result<Yaml, E> {
        Ok(Yaml::Null)
    }
    fn visit_bool<E>(self, v: bool) -> Result<Yaml, E> {
        Ok(Yaml::Bool(v))
    }
    fn visit_i64<E>(self, v: i64) -> Result<Yaml, E> {
        Ok(Yaml::Number(v.into()))
    }
    fn visit_u64<E>(self, v: u64) -> Result<Yaml, E> {
        Ok(Yaml::Number(v.into()))
    }
    // Match Markdown's JSON representation outside the 64-bit integer range.
    fn visit_i128<E: de::Error>(self, v: i128) -> Result<Yaml, E> {
        self.visit_f64(v.to_string().parse().map_err(E::custom)?)
    }
    fn visit_u128<E: de::Error>(self, v: u128) -> Result<Yaml, E> {
        self.visit_f64(v.to_string().parse().map_err(E::custom)?)
    }
    fn visit_f64<E>(self, v: f64) -> Result<Yaml, E> {
        Ok(serde_json::Number::from_f64(v).map_or(Yaml::NonFinite, Yaml::Number))
    }
    fn visit_str<E>(self, v: &str) -> Result<Yaml, E> {
        Ok(Yaml::String(v.to_owned()))
    }
    fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Yaml, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(Yaml::Sequence(items))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Yaml, A::Error> {
        let mut entries = Vec::new();
        while let Some(entry) = map.next_entry()? {
            entries.push(entry);
        }
        Ok(Yaml::Mapping(entries))
    }
    fn visit_enum<A: de::EnumAccess<'de>>(self, tag: A) -> Result<Yaml, A::Error> {
        let (_, value) = tag.variant::<String>()?;
        de::VariantAccess::newtype_variant::<de::IgnoredAny>(value)?;
        Ok(Yaml::Tagged)
    }
}

/// The name of the one argument the default declaration holds.
pub(crate) const TEXT_FIELD: &str = "text";

/// The description of the default declaration's one argument.
const TEXT_DESCRIPTION: &str = "Freeform text for this prompt";

/// Every keyword a node may hold, as a refusal lists them.
const KEYWORDS: &str = "`type`, `properties`, `required`, `additionalProperties`, `items`, \
                        `enum`, `description`, and `default`";

/// A schema keyword selects one slot in a [`RawNode`].
#[derive(Clone, Copy)]
enum Keyword {
    Type,
    Properties,
    Required,
    AdditionalProperties,
    Items,
    Enum,
    Description,
    Default,
}

/// The six type words, in the order a refusal lists them.
const TYPE_WORDS: [&str; 6] = ["string", "boolean", "integer", "number", "array", "object"];

/// The most characters of a refused string a refusal shows.
const SHOWN_CHARACTERS: usize = 40;

/// 2^63, one past the largest integer 64 bits hold.
const ABOVE_INTEGERS: f64 = 9_223_372_036_854_775_808.0;

/// A key of a contract map: how it is checked and how an error names it.
pub(crate) trait ContractKey: Ord {
    /// Refuses a key the map's grammar does not allow.
    fn check(&self, what: &str) -> Result<(), String>;

    /// The key as an error names it.
    fn shown(&self) -> &str;
}

/// Refuses `name` unless it follows the alias grammar, naming it as a
/// `what`, such as `argument name`, in the refusal.
pub(crate) fn check_alias(name: &str, what: &str) -> Result<(), String> {
    if is_alias(name) {
        Ok(())
    } else {
        Err(format!(
            "invalid {what} `{name}`: expected [A-Za-z][A-Za-z0-9_-]{{0,63}}"
        ))
    }
}

impl ContractKey for String {
    fn check(&self, what: &str) -> Result<(), String> {
        check_alias(self, what)
    }

    fn shown(&self) -> &str {
        self.as_str()
    }
}

impl ContractKey for ModelRole {
    /// A role name is validated against `[a-z][a-z0-9_-]{0,63}` while it deserializes.
    fn check(&self, _what: &str) -> Result<(), String> {
        Ok(())
    }

    fn shown(&self) -> &str {
        self.as_str()
    }
}

/// Deserializes a contract map (`models`, and each `properties` map under
/// `args`): keys of type `K` checked by [`ContractKey`], values deserialized
/// as `T`, duplicates rejected. `what` names the keys in every error.
pub(crate) fn deserialize_contract_map<'de, D, K, T>(
    deserializer: D,
    what: &'static str,
) -> Result<BTreeMap<K, T>, D::Error>
where
    D: Deserializer<'de>,
    K: ContractKey + Deserialize<'de>,
    T: Deserialize<'de>,
{
    deserializer.deserialize_any(MapVisitor {
        what,
        _marker: PhantomData,
    })
}

/// The visitor behind [`deserialize_contract_map`]: a streaming map walk so
/// rejections keep their source position.
struct MapVisitor<K, T> {
    /// The key kind (`model role` or `argument name`), for error messages.
    what: &'static str,
    /// The key and value types, without ownership or variance claims.
    _marker: PhantomData<fn() -> (K, T)>,
}

impl<'de, K, T> Visitor<'de> for MapVisitor<K, T>
where
    K: ContractKey + Deserialize<'de>,
    T: Deserialize<'de>,
{
    type Value = BTreeMap<K, T>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "a map of {} keys to declarations", self.what)
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let what = self.what;
        let mut entries: BTreeMap<K, T> = BTreeMap::new();
        while let Some(key) = map.next_key::<K>()? {
            key.check(what).map_err(de::Error::custom)?;
            match entries.entry(key) {
                Entry::Occupied(entry) => {
                    return Err(de::Error::custom(format!(
                        "duplicate {what} `{}`: contract map keys must be unique",
                        entry.key().shown()
                    )));
                }
                Entry::Vacant(entry) => {
                    entry.insert(map.next_value::<T>()?);
                }
            }
        }
        Ok(entries)
    }
}

/// A prompt without an `args` key accepts one optional string named `text`.
pub(crate) fn default_root() -> Node {
    let text = Node {
        kind: Kind::String { choices: None },
        description: Some(TEXT_DESCRIPTION.to_owned()),
        default: None,
    };
    Node {
        kind: Kind::Object(ObjectNode {
            fields: BTreeMap::from([(TEXT_FIELD.to_owned(), text)]),
            required: BTreeSet::new(),
            open: false,
        }),
        description: None,
        default: None,
    }
}

/// A root must be an object. The ordinary Node deserializer reads a field.
pub(crate) fn deserialize_root<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Node, D::Error> {
    NodeSeed(Place::Root).deserialize(deserializer)
}

/// One node of a declaration: its type with what that type declares, its
/// description, and its default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Node {
    /// The node's type and the keywords that belong to it.
    kind: Kind,
    /// The human-readable description.
    description: Option<String>,
    /// The value a field of this node takes when the caller leaves it
    /// out. It matches the node, and its own missing fields hold their
    /// defaults.
    default: Option<Json>,
}

/// A node's type, with the keywords that belong to that type.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    /// A JSON string, one of `choices` when the node has an `enum`.
    String {
        /// The strings the node's `enum` lists.
        choices: Option<Vec<String>>,
    },
    /// JSON `true` or `false`.
    Boolean,
    /// A JSON number with no fractional part that fits in 64 bits, one of
    /// `choices` when the node has an `enum`.
    Integer {
        /// The integers the node's `enum` lists.
        choices: Option<Vec<i64>>,
    },
    /// Any JSON number.
    Number,
    /// A JSON array whose every item matches `items`.
    Array {
        /// The node of each item.
        items: Box<Node>,
    },
    /// A JSON object.
    Object(ObjectNode),
}

impl Kind {
    /// The word a declaration writes under `type`.
    fn word(&self) -> &'static str {
        let tw = match self {
            Kind::String { .. } => TypeWord::String,
            Kind::Boolean => TypeWord::Boolean,
            Kind::Integer { .. } => TypeWord::Integer,
            Kind::Number => TypeWord::Number,
            Kind::Array { .. } => TypeWord::Array,
            Kind::Object(_) => TypeWord::Object,
        };
        tw.word()
    }

    /// The type with its article, as a refusal names what a value must be.
    fn expected(&self) -> &'static str {
        match self {
            Kind::String { .. } => "a string",
            Kind::Boolean => "a boolean",
            Kind::Integer { .. } => "an integer",
            Kind::Number => "a number",
            Kind::Array { .. } => "an array",
            Kind::Object(_) => "an object",
        }
    }
}

/// What an `object` node declares.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ObjectNode {
    /// The declared fields, by name.
    fields: BTreeMap<String, Node>,
    /// The names of the fields a caller must send.
    required: BTreeSet<String>,
    /// Whether the object also takes fields it does not declare.
    open: bool,
}

impl Node {
    /// The node as plain JSON Schema.
    pub(crate) fn to_json(&self) -> Json {
        let mut schema = Map::new();
        schema.insert("type".to_owned(), self.kind.word().into());
        if let Some(description) = &self.description {
            schema.insert("description".to_owned(), description.clone().into());
        }
        if let Some(default) = &self.default {
            schema.insert("default".to_owned(), default.clone());
        }
        match &self.kind {
            Kind::String {
                choices: Some(choices),
            } => {
                schema.insert("enum".to_owned(), choices.clone().into());
            }
            Kind::Integer {
                choices: Some(choices),
            } => {
                schema.insert("enum".to_owned(), choices.clone().into());
            }
            Kind::Array { items } => {
                schema.insert("items".to_owned(), items.to_json());
            }
            Kind::Object(object) => {
                let properties = object
                    .fields
                    .iter()
                    .map(|(name, node)| (name.clone(), node.to_json()))
                    .collect::<Map<String, Json>>();
                schema.insert("properties".to_owned(), Json::Object(properties));
                if !object.required.is_empty() {
                    let required: Vec<&str> = object.required.iter().map(String::as_str).collect();
                    schema.insert("required".to_owned(), required.into());
                }
                schema.insert("additionalProperties".to_owned(), object.open.into());
            }
            Kind::String { choices: None }
            | Kind::Integer { choices: None }
            | Kind::Boolean
            | Kind::Number => {}
        }
        Json::Object(schema)
    }
}

/// A field's node, which the `properties` map deserializes.
impl<'de> Deserialize<'de> for Node {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        NodeSeed(Place::Field).deserialize(deserializer)
    }
}

/// Where a node sits in a declaration, which decides whether it takes a
/// `default` and which type it must have.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    /// The root of the declaration.
    Root,
    /// A field under `properties`.
    Field,
    /// The node under `items`.
    Items,
}

/// Deserializes and visits the node at one [`Place`].
struct NodeSeed(Place);

impl<'de> DeserializeSeed<'de> for NodeSeed {
    type Value = Node;

    fn deserialize<D>(self, deserializer: D) -> Result<Node, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for NodeSeed {
    type Value = Node;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a map of schema keywords")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Node, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut raw = RawNode::default();
        while let Some(keyword) = map.next_key_seed(KeySeed)? {
            raw.read(keyword, &mut map)?;
        }
        raw.into_node(self.0).map_err(de::Error::custom)
    }
}

/// Reads one map key as a schema keyword, refusing any unknown
/// keyword where the key stands so the refusal keeps the key's own line
/// and column.
struct KeySeed;

impl<'de> DeserializeSeed<'de> for KeySeed {
    type Value = Keyword;

    fn deserialize<D>(self, deserializer: D) -> Result<Keyword, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_str(self)
    }
}

impl Visitor<'_> for KeySeed {
    type Value = Keyword;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a schema keyword")
    }

    fn visit_str<E>(self, text: &str) -> Result<Keyword, E>
    where
        E: de::Error,
    {
        match text {
            "type" => Ok(Keyword::Type),
            "properties" => Ok(Keyword::Properties),
            "required" => Ok(Keyword::Required),
            "additionalProperties" => Ok(Keyword::AdditionalProperties),
            "items" => Ok(Keyword::Items),
            "enum" => Ok(Keyword::Enum),
            "description" => Ok(Keyword::Description),
            "default" => Ok(Keyword::Default),
            _ => Err(E::custom(format!(
                "unknown keyword {text:?}; the keywords are {KEYWORDS}"
            ))),
        }
    }
}

/// The word under a node's `type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
enum TypeWord {
    String = 0,
    Boolean = 1,
    Integer = 2,
    Number = 3,
    Array = 4,
    Object = 5,
}

impl<'de> Deserialize<'de> for TypeWord {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_str(TypeWordVisitor)
    }
}

/// Reads the value of `type` as one [`TypeWord`], refusing any other word
/// and any value that is not one word, such as a list of words.
struct TypeWordVisitor;

impl Visitor<'_> for TypeWordVisitor {
    type Value = TypeWord;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(
            "one type word: `string`, `boolean`, `integer`, `number`, `array`, or `object`",
        )
    }

    fn visit_str<E>(self, text: &str) -> Result<TypeWord, E>
    where
        E: de::Error,
    {
        match text {
            "string" => Ok(TypeWord::String),
            "boolean" => Ok(TypeWord::Boolean),
            "integer" => Ok(TypeWord::Integer),
            "number" => Ok(TypeWord::Number),
            "array" => Ok(TypeWord::Array),
            "object" => Ok(TypeWord::Object),
            other => Err(E::unknown_variant(other, &TYPE_WORDS)),
        }
    }
}

impl TypeWord {
    /// The word as a declaration writes it.
    fn word(self) -> &'static str {
        TYPE_WORDS[self as usize]
    }
}

/// The fields under `properties`: a map from each argument name, checked
/// against the name grammar, to its node, with no name declared twice.
struct Fields(BTreeMap<String, Node>);

impl<'de> Deserialize<'de> for Fields {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserialize_contract_map(deserializer, "argument name").map(Fields)
    }
}

/// The keywords one node wrote, as read, before they are checked against
/// each other.
#[derive(Default)]
struct RawNode {
    kind: Option<TypeWord>,
    fields: Option<BTreeMap<String, Node>>,
    required: Option<Vec<String>>,
    open: Option<bool>,
    items: Option<Node>,
    choices: Option<Vec<Yaml>>,
    description: Option<String>,
    default: Option<Yaml>,
}

impl RawNode {
    /// Refuse a repeated keyword before reading its second value, even
    /// when the first value was an explicit YAML null.
    fn read<'de, A>(&mut self, keyword: Keyword, map: &mut A) -> Result<(), A::Error>
    where
        A: MapAccess<'de>,
    {
        fn once<T, E: de::Error>(
            slot: &mut Option<T>,
            name: &str,
            read: impl FnOnce() -> Result<T, E>,
        ) -> Result<(), E> {
            if slot.is_some() {
                return Err(E::custom(format!("keyword `{name}` is written twice")));
            }
            *slot = Some(read()?);
            Ok(())
        }

        match keyword {
            Keyword::Type => once(&mut self.kind, "type", || map.next_value()),
            Keyword::Properties => once(&mut self.fields, "properties", || {
                Ok(map.next_value::<Fields>()?.0)
            }),
            Keyword::Required => once(&mut self.required, "required", || map.next_value()),
            Keyword::AdditionalProperties => {
                once(&mut self.open, "additionalProperties", || map.next_value())
            }
            Keyword::Items => once(&mut self.items, "items", || {
                map.next_value_seed(NodeSeed(Place::Items))
            }),
            Keyword::Enum => once(&mut self.choices, "enum", || map.next_value()),
            Keyword::Description => once(&mut self.description, "description", || map.next_value()),
            Keyword::Default => once(&mut self.default, "default", || map.next_value()),
        }
    }

    /// Checks the keywords against each other and against the node's
    /// `place`, and builds the node. The refusal is the text after the
    /// node's path.
    fn into_node(self, place: Place) -> Result<Node, String> {
        let Some(kind) = self.kind else {
            return Err(
                "a node needs a `type`: `string`, `boolean`, `integer`, `number`, `array`, or \
                 `object`"
                    .to_owned(),
            );
        };
        if place == Place::Root && kind != TypeWord::Object {
            return Err(format!(
                "the root of `args` must be `type: object`, and it is `{}`",
                kind.word()
            ));
        }
        if let Some((keyword, applies)) = self.misplaced(kind) {
            return Err(format!(
                "`{keyword}` applies to {applies}, and this node is `{}`",
                kind.word()
            ));
        }
        match (place, &self.default) {
            (Place::Root, Some(_)) => {
                return Err("the root of `args` takes no `default`".to_owned());
            }
            (Place::Items, Some(_)) => return Err("a list item takes no `default`".to_owned()),
            _ => {}
        }
        let kind = match kind {
            TypeWord::String => Kind::String {
                choices: self.choices.map(string_choices).transpose()?,
            },
            TypeWord::Integer => Kind::Integer {
                choices: self.choices.map(integer_choices).transpose()?,
            },
            TypeWord::Boolean => Kind::Boolean,
            TypeWord::Number => Kind::Number,
            TypeWord::Array => Kind::Array {
                items: Box::new(self.items.ok_or("an `array` node needs `items`")?),
            },
            TypeWord::Object => Kind::Object(object_node(self.fields, self.required, self.open)?),
        };
        let mut node = Node {
            kind,
            description: self.description,
            default: None,
        };
        if let Some(default) = &self.default {
            node.default = default_of(&node, default)?;
        }
        Ok(node)
    }

    /// The first keyword the node holds that does not apply to `kind`,
    /// with the nodes it applies to.
    fn misplaced(&self, kind: TypeWord) -> Option<(&'static str, &'static str)> {
        let object = kind == TypeWord::Object;
        let listed = matches!(kind, TypeWord::String | TypeWord::Integer);
        [
            (
                self.items.is_some() && kind != TypeWord::Array,
                "items",
                "an `array` node",
            ),
            (
                self.fields.is_some() && !object,
                "properties",
                "an `object` node",
            ),
            (
                self.required.is_some() && !object,
                "required",
                "an `object` node",
            ),
            (
                self.open.is_some() && !object,
                "additionalProperties",
                "an `object` node",
            ),
            (
                self.choices.is_some() && !listed,
                "enum",
                "a `string` or an `integer` node",
            ),
        ]
        .into_iter()
        .find(|(misplaced, ..)| *misplaced)
        .map(|(_, keyword, applies)| (keyword, applies))
    }
}

/// What an `object` node declares, from its three keywords: `required`
/// names only declared fields, each once.
fn object_node(
    fields: Option<BTreeMap<String, Node>>,
    required: Option<Vec<String>>,
    open: Option<bool>,
) -> Result<ObjectNode, String> {
    let fields = fields.unwrap_or_default();
    let mut names = BTreeSet::new();
    for name in required.unwrap_or_default() {
        if !fields.contains_key(&name) {
            return Err(format!(
                "`required` names `{name}`, which `properties` does not declare"
            ));
        }
        if let Some(name) = names.replace(name) {
            return Err(format!("`required` names `{name}` twice"));
        }
    }
    Ok(ObjectNode {
        fields,
        required: names,
        open: open.unwrap_or(false),
    })
}

/// Collects non-empty unique `enum` choices extracted by `extract`.
fn collect_choices<T: Eq + std::hash::Hash>(
    listed: Vec<Yaml>,
    extract: impl Fn(Yaml) -> Result<T, String>,
    dup: impl Fn(&T) -> String,
) -> Result<Vec<T>, String> {
    // Small declarations need only the result vector. For larger ones
    // avoid scanning all previous choices on each insertion.
    if listed.len() > 16 {
        let mut choices = indexmap::IndexSet::with_capacity(listed.len());
        for value in listed {
            let (at, fresh) = choices.insert_full(extract(value)?);
            if !fresh {
                return Err(format!("`enum` lists {} twice", dup(&choices[at])));
            }
        }
        return Ok(choices.into_iter().collect());
    }
    let mut choices: Vec<T> = Vec::with_capacity(listed.len());
    for value in listed {
        let item = extract(value)?;
        if choices.contains(&item) {
            return Err(format!("`enum` lists {} twice", dup(&item)));
        }
        choices.push(item);
    }
    if choices.is_empty() {
        return Err("`enum` lists no value".to_owned());
    }
    Ok(choices)
}

/// The strings a `string` node's `enum` lists: at least one, each once.
fn string_choices(listed: Vec<Yaml>) -> Result<Vec<String>, String> {
    collect_choices(
        listed,
        |value| match value {
            Yaml::String(text) => Ok(text),
            _ => Err(format!(
                "the `enum` of a `string` node lists strings, and it lists {}",
                yaml_kind(&value)
            )),
        },
        |text| format!("{text:?}"),
    )
}

/// The integers an `integer` node's `enum` lists: at least one, each once.
fn integer_choices(listed: Vec<Yaml>) -> Result<Vec<i64>, String> {
    collect_choices(
        listed,
        |value| {
            let number = match &value {
                Yaml::Number(n) => Some(n),
                _ => None,
            };
            number.and_then(serde_json::Number::as_i64).ok_or_else(|| {
                match number.and_then(serde_json::Number::as_u64) {
                    Some(large) => format!(
                        "the `enum` of an `integer` node lists integers that fit in 64 bits, and \
                     it lists {large}"
                    ),
                    None => format!(
                        "the `enum` of an `integer` node lists integers, and it lists {}",
                        yaml_kind(&value)
                    ),
                }
            })
        },
        i64::to_string,
    )
}

/// The default `node` declares: `written` as JSON, matched against the
/// node, with its own missing fields filled. A YAML null declares none.
fn default_of(node: &Node, written: &Yaml) -> Result<Option<Json>, String> {
    let mut default = yaml_to_json(written).map_err(|why| format!("the default holds {why}"))?;
    if default.is_null() {
        return Ok(None);
    }
    let mut path = String::new();
    check(node, &mut default, &mut path, Checked::Default)
        .map_err(|mismatch| mismatch.of_default())
        .map(|()| Some(default))
}

/// `value` as JSON, or what in it has no JSON form: a number that is not
/// finite, a key that is not a string, or a tagged value.
fn yaml_to_json(value: &Yaml) -> Result<Json, &'static str> {
    match value {
        Yaml::Null => Ok(Json::Null),
        Yaml::Bool(flag) => Ok(Json::Bool(*flag)),
        Yaml::Number(number) => Ok(Json::Number(number.clone())),
        Yaml::NonFinite => Err("a number that is not finite"),
        Yaml::String(text) => Ok(Json::String(text.clone())),
        Yaml::Sequence(items) => items.iter().map(yaml_to_json).collect(),
        Yaml::Mapping(entries) => {
            let mut object = Map::new();
            for (key, value) in entries {
                let Yaml::String(name) = key else {
                    return Err("a key that is not a string");
                };
                object.insert(name.clone(), yaml_to_json(value)?);
            }
            Ok(Json::Object(object))
        }
        Yaml::Tagged => Err("a tagged value"),
    }
}

/// Names the YAML kind of `value`, with its article, for a refusal.
fn yaml_kind(value: &Yaml) -> &'static str {
    match value {
        Yaml::Null => "a null",
        Yaml::Bool(_) => "a boolean",
        Yaml::Number(number) if number.is_i64() || number.is_u64() => "an integer",
        Yaml::Number(_) | Yaml::NonFinite => "a number",
        Yaml::String(_) => "a string",
        Yaml::Sequence(_) => "a sequence",
        Yaml::Mapping(_) => "a mapping",
        Yaml::Tagged => "a tagged value",
    }
}

/// One value that does not match its node.
struct Mismatch {
    /// The tag of the rule the value broke, the failure's `Reason` fact.
    reason: &'static str,
    /// The argument the value belongs to as a path from the root, such as
    /// `opts.depth` or `focus[1]`, where a list index counts from 0. It is
    /// empty for the checked value itself.
    name: String,
    /// What the rule requires and what the value is, as the words that
    /// follow the argument's name.
    detail: String,
}

impl Mismatch {
    /// The refusal of a declared default this mismatch was found in: the
    /// text after the node's path.
    fn of_default(&self) -> String {
        if self.name.is_empty() {
            format!("the default {}", self.detail)
        } else {
            format!("the default's `{}` {}", self.name, self.detail)
        }
    }

    /// The failure of a caller or a chain whose arguments hold this mismatch.
    fn into_error(self) -> Error {
        make_args_error(
            self.reason,
            Some(&self.name),
            format!("argument `{}` {}", self.name, self.detail),
        )
    }
}

/// Reads `text` as the arguments `schema` declares and returns the object
/// a run holds: the caller's fields, with each missing field's default.
///
/// # Errors
/// Returns an `ArgsInvalid` failure with no location, whose `Reason` fact
/// is `not_json` for text that is not JSON, and otherwise the failure of
/// [`accept_value`].
pub(crate) fn accept(schema: &Node, text: &str) -> Result<Json, Error> {
    let args: Json = serde_json::from_str(text).map_err(|cause| {
        make_args_error("not_json", None, "the arguments are not valid JSON").with_cause(&cause)
    })?;
    accept_value(schema, args)
}

/// Checks `args` as the arguments `schema` declares and returns the
/// object a chain holds: the given fields, with each missing field's
/// default.
///
/// # Errors
/// Returns an `ArgsInvalid` failure with no location, whose `Reason` fact
/// is `not_an_object` for any JSON but an object, and `required`, `type`,
/// `enum`, or `undeclared` for the first value that does not match, whose
/// path is the `Name` fact.
pub(crate) fn accept_value(schema: &Node, mut args: Json) -> Result<Json, Error> {
    if !args.is_object() {
        return Err(make_args_error(
            "not_an_object",
            None,
            format!(
                "the arguments must be a JSON object, got {}",
                json_kind(&args)
            ),
        ));
    }
    let mut path = String::new();
    check(schema, &mut args, &mut path, Checked::Arguments).map_err(Mismatch::into_error)?;
    Ok(args)
}

/// What a checked value is, which words the refusal of a field that the
/// value's own object does not declare.
#[derive(Debug, Clone, Copy)]
enum Checked {
    /// A caller's or a chain's arguments, whose own object is the root of
    /// the declaration.
    Arguments,
    /// A declared default, whose own object is the node that declares it.
    Default,
}

/// Checks `value`, the argument at `path`, against `node`, filling the
/// default of each missing field inside it and turning each whole number
/// under an `integer` node into an integer. `checked` says what the value
/// with the empty name is.
fn check(
    node: &Node,
    value: &mut Json,
    path: &mut String,
    checked: Checked,
) -> Result<(), Mismatch> {
    let mismatch = |reason, name: &str, detail: String| Mismatch {
        reason,
        name: name.to_owned(),
        detail,
    };
    let wrong_type = |name: &str, value: &Json| {
        mismatch(
            "type",
            name,
            format!("must be {}, got {}", node.kind.expected(), json_kind(value)),
        )
    };
    match &node.kind {
        Kind::String { choices } => {
            let Json::String(text) = value else {
                return Err(wrong_type(path, value));
            };
            match choices {
                Some(choices) if !choices.contains(text) => {
                    Err(mismatch("enum", path, enum_detail(choices, shown(text))))
                }
                _ => Ok(()),
            }
        }
        Kind::Boolean if value.is_boolean() => Ok(()),
        Kind::Number if value.is_number() => Ok(()),
        Kind::Boolean | Kind::Number => Err(wrong_type(path, value)),
        Kind::Integer { choices } => {
            let integer = whole(value).map_err(|detail| mismatch("type", path, detail))?;
            *value = integer.into();
            match choices {
                Some(choices) if !choices.contains(&integer) => {
                    Err(mismatch("enum", path, enum_detail(choices, integer)))
                }
                _ => Ok(()),
            }
        }
        Kind::Array { items } => {
            let Json::Array(list) = value else {
                return Err(wrong_type(path, value));
            };
            let prev = path.len();
            for (index, item) in list.iter_mut().enumerate() {
                let _ = fmt::Write::write_fmt(path, format_args!("[{index}]"));
                check(items, item, path, checked)?;
                path.truncate(prev);
            }
            Ok(())
        }
        Kind::Object(object) => {
            let Json::Object(fields) = value else {
                return Err(wrong_type(path, value));
            };
            check_fields(object, fields, path, checked)
        }
    }
}

/// Checks the `fields` of the object at `path` against `object`: each
/// declared field in name order, then the first undeclared field. A
/// declared field that is left out takes its default, and one with no
/// default is refused when the object requires it.
fn check_fields(
    object: &ObjectNode,
    fields: &mut Map<String, Json>,
    path: &mut String,
    checked: Checked,
) -> Result<(), Mismatch> {
    let prev = path.len();
    for (field, node) in &object.fields {
        if !path.is_empty() {
            path.push('.');
        }
        path.push_str(field);
        let required = object.required.contains(field);
        // A null for a field that is not required is the field left out.
        if !required && fields.get(field).is_some_and(Json::is_null) {
            fields.remove(field);
        }
        match fields.get_mut(field) {
            Some(Json::Null) => {
                return Err(Mismatch {
                    reason: "required",
                    name: path.clone(),
                    detail: "is required, got null".to_owned(),
                });
            }
            Some(value) => check(node, value, path, checked)?,
            None => match &node.default {
                Some(default) => {
                    fields.insert(field.clone(), default.clone());
                }
                None if required => {
                    return Err(Mismatch {
                        reason: "required",
                        name: path.clone(),
                        detail: "is required".to_owned(),
                    });
                }
                None => {}
            },
        }
        path.truncate(prev);
    }
    if object.open {
        return Ok(());
    }
    match fields.keys().find(|key| !object.fields.contains_key(*key)) {
        Some(undeclared) => Err(Mismatch {
            reason: "undeclared",
            name: if path.is_empty() {
                undeclared.clone()
            } else {
                format!("{path}.{undeclared}")
            },
            detail: format!("is not declared; {}", declared(object, path, checked)),
        }),
        None => Ok(()),
    }
}

/// Names the fields the object named `name` declares, for the refusal of
/// an undeclared one. The object with the empty name is the root of the
/// declaration for a caller's or a chain's arguments, and the declaring
/// node for a default.
fn declared(object: &ObjectNode, name: &str, checked: Checked) -> String {
    let names: Vec<String> = object
        .fields
        .keys()
        .map(|field| format!("`{field}`"))
        .collect();
    let names = names.join(", ");
    match (name.is_empty(), names.is_empty(), checked) {
        (true, true, Checked::Arguments) => "the prompt declares no arguments".to_owned(),
        (true, false, Checked::Arguments) => format!("the declared arguments are {names}"),
        (true, true, Checked::Default) => "this node declares no fields".to_owned(),
        (true, false, Checked::Default) => format!("the declared fields of this node are {names}"),
        (false, true, _) => format!("`{name}` declares no fields"),
        (false, false, _) => format!("the declared fields of `{name}` are {names}"),
    }
}

/// The integer `value` holds: an integer as it is, and a number with no
/// fractional part that 64 bits hold as that integer. A number that is
/// not written as a 64-bit integer is read as a float, and one whose
/// float is at either end of the 64-bit range is refused, because digits
/// past the range round to that end. Otherwise the refusal's words after
/// the argument's name.
fn whole(value: &Json) -> Result<i64, String> {
    let Json::Number(number) = value else {
        return Err(format!("must be an integer, got {}", json_kind(value)));
    };
    if let Some(integer) = number.as_i64() {
        return Ok(integer);
    }
    match number.as_f64() {
        Some(float) if float.fract() != 0.0 => Err("must be an integer, got number".to_owned()),
        Some(float) if !number.is_u64() && float.abs() < ABOVE_INTEGERS => {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "the float is a whole number inside i64's range"
            )]
            let integer = float as i64;
            Ok(integer)
        }
        _ => Err(format!(
            "must be an integer that fits in 64 bits, got {number}"
        )),
    }
}

/// Write the choices in declaration order directly into the refusal.
/// Debug quotes strings and prints the integer choices in decimal.
fn enum_detail<T: fmt::Debug>(choices: &[T], got: impl fmt::Display) -> String {
    use std::fmt::Write as _;

    let mut detail = String::from("must be one of ");
    for (index, choice) in choices.iter().enumerate() {
        if index != 0 {
            detail.push_str(", ");
        }
        let _ = write!(detail, "{choice:?}");
    }
    let _ = write!(detail, ", got {got}");
    detail
}

/// A refused string as a refusal shows it: quoted, and cut after
/// [`SHOWN_CHARACTERS`] characters.
fn shown(text: &str) -> String {
    let mut clipped: String = text.chars().take(SHOWN_CHARACTERS).collect();
    if clipped.len() < text.len() {
        clipped.push_str("...");
    }
    format!("{clipped:?}")
}

/// Names the JSON type of `value`, with `integer` for a number written
/// with no fraction and no exponent, and `number` for any other.
fn json_kind(value: &Json) -> &'static str {
    match value {
        Json::Null => "null",
        Json::Bool(_) => "boolean",
        Json::Number(number) if number.is_i64() || number.is_u64() => "integer",
        Json::Number(_) => "number",
        Json::String(_) => "string",
        Json::Array(_) => "array",
        Json::Object(_) => "object",
    }
}

/// Builds the failure of a caller or a chain whose arguments do not match:
/// `message` under `ArgsInvalid`, with the `Reason` fact `reason` and, for
/// one argument, its path as the `Name` fact. The prose is the message and
/// then the code's default.
fn make_args_error(reason: &str, name: Option<&str>, message: impl Into<String>) -> Error {
    let code = ErrorCode::ArgsInvalid;
    let message = message.into();
    let prose = format!("{message}. {}", code.prose());
    let mut error = Error::new(code, message, prose);
    error.facts.insert(ErrorFact::Reason, reason.into());
    if let Some(name) = name {
        error.facts.insert(ErrorFact::Name, name.into());
    }
    error
}

#[cfg(test)]
#[path = "args-tests.rs"]
mod tests;

#[test]
fn wide_yaml_numbers_reach_schema_validation() {
    for text in ["108176814619778619437", "-108176814619778619437"] {
        let value: Yaml = serde_saphyr::from_str(text).expect("wide number");
        assert!(matches!(value, Yaml::Number(n) if n.is_f64()));
    }
}
