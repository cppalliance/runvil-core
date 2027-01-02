//! Splits a prompt file's YAML frontmatter from its Markdown body, validates
//! the header schema, and models the parsed declarations as [`Frontmatter`],
//! [`RoleRequirements`], and [`MAX_TOOL_ITERATIONS`].
//!
//! Reach for this module (private to `runvil-prompt`, with its three public
//! items re-exported at the crate root) when splitting or decoding frontmatter
//! and recording top-level key line numbers for diagnostics, or when reading
//! parsed header declarations through [`Frontmatter`]. Direct [`Deserialize`]
//! on [`Frontmatter`] lets you inspect standalone YAML header text without a
//! Markdown body or linked prompts.
//!
//! Pick [`Prompt::parse`](crate::Prompt::parse) instead when you need a full
//! prompt validated, including body sections, compiled Lua fences, and
//! reachable linked prompts. Pick [`crate::detail::key_line`] to look up a
//! top-level key's 1-based file line on an already parsed prompt, or
//! [`crate::detail::accept_args`] and [`crate::detail::accept_args_value`] to
//! check caller arguments against the parsed `args` declaration. Pick
//! `runvil-engine` when you are outside the Engine or want to execute a
//! prompt.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::num::NonZeroU32;
use std::ops::Range;
use std::sync::Arc;

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag};
use runvil_engine_types::packs::PackRef;
use runvil_models::CapabilityDirective;
use runvil_types::{ErrorCode, ModelRole, ToolDescriptor};
use serde::Deserialize;

use crate::args::{check_alias, deserialize_contract_map};
use crate::{Result, args, error, fence};

/// The frontmatter key that lists a prompt's prompts.
pub(crate) const PROMPTS_KEY: &str = "prompts";

/// The behavior hints a prompt declares under `annotations:`, for
/// publishing the prompt as a tool. The Engine never reads them.
///
/// Deserialization accepts a map of the four camelCase hint keys, each
/// a boolean or `null`, and rejects unknown or duplicate keys. All hint
/// combinations are preserved; write hints have no meaning when
/// `readOnlyHint` is true.
///
/// No default is filled in, because MCP's defaults differ between hints
/// (`destructiveHint` and `openWorldHint` default to true): a hint the
/// prompt left out stays unset, so the published tool carries only what
/// the prompt said.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, expecting = "a map of behavior hints")]
struct RawAnnotations {
    /// The `readOnlyHint` the prompt wrote.
    #[serde(rename = "readOnlyHint")]
    read_only: Option<bool>,
    /// The `destructiveHint` the prompt wrote.
    #[serde(rename = "destructiveHint")]
    destructive: Option<bool>,
    /// The `idempotentHint` the prompt wrote.
    #[serde(rename = "idempotentHint")]
    idempotent: Option<bool>,
    /// The `openWorldHint` the prompt wrote.
    #[serde(rename = "openWorldHint")]
    open_world: Option<bool>,
}

/// Model requirements a prompt declares for one [`ModelRole`] under the
/// `models:` frontmatter key.
///
/// Obtain a value through [`Frontmatter::role_requirements`] or
/// [`Frontmatter::models`] after parsing a prompt or deserializing
/// [`Frontmatter`]; there is no public constructor.
///
/// An empty table such as `writer: {}` declares a scalar. `multiple: true`
/// declares a list with optional inclusive `min` and `max` counts. Inspect
/// [`Prompt::model_requirements`](crate::Prompt::model_requirements) for
/// effective counts and capabilities across the graph.
///
/// Each declaration requires text output and tool calls by default. The
/// `requires` list accepts `vision` (image input), `images` (image output),
/// `no-tools` (optional tools) and `no-text` (optional text and tools) once
/// each. A linked prompt can add requirements even on an untaken branch.
///
/// # Validation
///
/// Frontmatter rejects unknown fields, invalid role names outside
/// `[a-z][a-z0-9_-]{0,63}`, and rejects `0`, negative numbers, or out-of-range
/// values for `min_context`. Parsing rejects `default: { fallback: ... }` and
/// self-cycles locally, and validates cross-prompt fallback targets, agreement,
/// and cycles when [`Prompt::parse`](crate::Prompt::parse) builds
/// [`Prompt::model_requirements`](crate::Prompt::model_requirements).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleRequirements {
    #[serde(default)]
    multiple: bool,
    #[serde(default)]
    min: Option<u32>,
    #[serde(default)]
    max: Option<u32>,
    /// Human-facing summary of this role's job.
    #[serde(default, deserialize_with = "role_description")]
    description: Option<String>,
    /// The minimum context window in tokens.
    #[serde(default)]
    min_context: Option<NonZeroU32>,
    /// The thinking requirement.
    #[serde(default)]
    thinking: Option<bool>,
    /// Optional fallback role used when this role has no direct assignment.
    #[serde(default)]
    fallback: Option<ModelRole>,
    #[serde(default, deserialize_with = "role_capabilities")]
    requires: Vec<CapabilityDirective>,
}

fn role_capabilities<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<CapabilityDirective>, D::Error> {
    // Inspect the actual YAML type so an explicit null cannot become an empty list.
    deserializer.deserialize_any(CapabilityList)
}

struct CapabilityList;

impl<'de> serde::de::Visitor<'de> for CapabilityList {
    type Value = Vec<CapabilityDirective>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a list of distinct requires keywords: vision, images, no-tools, no-text")
    }

    fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
        Err(E::custom(
            "expected a requires list, got null; use [] for defaults",
        ))
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(
        self,
        mut seq: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut directives = Vec::new();
        while let Some(next) = seq.next_element_seed(CapabilityWord(&directives))? {
            directives.push(next);
        }
        Ok(directives)
    }
}

// Reject duplicates while visiting the offending item so YAML reports its
// exact position, including in a multiline list in a trailing fence.
struct CapabilityWord<'a>(&'a [CapabilityDirective]);

impl<'de> serde::de::DeserializeSeed<'de> for CapabilityWord<'_> {
    type Value = CapabilityDirective;

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl serde::de::Visitor<'_> for CapabilityWord<'_> {
    type Value = CapabilityDirective;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("vision, images, no-tools or no-text")
    }

    fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
        Err(E::custom("expected a requires keyword, got null"))
    }

    fn visit_str<E: serde::de::Error>(self, word: &str) -> std::result::Result<Self::Value, E> {
        let directive = match word {
            "vision" => CapabilityDirective::ImageInput,
            "images" => CapabilityDirective::ImageOutput,
            "no-tools" => CapabilityDirective::OptionalTools,
            "no-text" => CapabilityDirective::OptionalText,
            _ => return Err(E::invalid_value(serde::de::Unexpected::Str(word), &self)),
        };
        if self.0.contains(&directive) {
            return Err(E::custom(format!("duplicate requires keyword `{word}`")));
        }
        Ok(directive)
    }
}

fn role_description<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Some(raw) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Err(serde::de::Error::custom(
            "role description must not be empty",
        ));
    }
    Ok(Some(raw))
}

impl RoleRequirements {
    pub(crate) fn declaration<'a>(
        &'a self,
        role: &'a ModelRole,
        file: &'a str,
        line: Option<NonZeroU32>,
    ) -> runvil_models::Declaration<'a> {
        runvil_models::Declaration {
            file,
            line,
            role,
            requires: &self.requires,
            multiple: self.multiple,
            min: self.min,
            max: self.max,
            description: self.description(),
            min_context: self.min_context(),
            thinking: self.thinking(),
            fallback: self.fallback(),
        }
    }

    /// Returns the human-facing summary declared for this role, or `None` when
    /// omitted or `null`.
    #[must_use]
    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    /// Returns the smallest context window, in tokens, allowed for a model
    /// filling this role, or `None` when the prompt declares no minimum.
    ///
    /// Deserialization guarantees any `Some` value is positive (rejecting `0`,
    /// negatives, and values outside `u32`). The caller is responsible for
    /// checking that the bound model meets this minimum before running.
    #[must_use]
    pub fn min_context(&self) -> Option<NonZeroU32> {
        self.min_context
    }

    /// Returns the thinking requirement for this role, or `None` when the
    /// prompt leaves it unset.
    ///
    /// `Some(true)` requires a model that can think and turns thinking on for
    /// the role's requests. `Some(false)` requires a model that can run
    /// without thinking and turns it off. The caller enforces this when
    /// binding models for a run.
    #[must_use]
    pub fn thinking(&self) -> Option<bool> {
        self.thinking
    }

    /// Returns the declared fallback role used when this role has no direct
    /// assignment, or `None` when no fallback is declared.
    #[must_use]
    pub fn fallback(&self) -> Option<&ModelRole> {
        self.fallback.as_ref()
    }
}

fn deserialize_models<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeMap<ModelRole, RoleRequirements>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_contract_map(deserializer, "model role")
}

/// Raw YAML deserialization target for [`Frontmatter`].
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFrontmatter {
    #[serde(deserialize_with = "prompt_name")]
    name: String,
    description: String,
    #[serde(default, deserialize_with = "title")]
    title: Option<String>,
    #[serde(default, deserialize_with = "declared_major")]
    runvil: Option<u32>,
    #[serde(default, deserialize_with = "max_tool_iterations")]
    max_tool_iterations: Option<NonZeroU32>,
    #[serde(default)]
    uses: Vec<PackRef>,
    #[serde(
        default = "args::default_root",
        deserialize_with = "args::deserialize_root"
    )]
    args: args::Node,
    #[serde(default, deserialize_with = "deserialize_models")]
    models: BTreeMap<ModelRole, RoleRequirements>,
    #[serde(default)]
    prompts: Vec<String>,
    #[serde(default, deserialize_with = "annotations")]
    annotations: RawAnnotations,
}

// Omission permits syntax inspection. An explicit null is a malformed declaration.
fn declared_major<'de, D>(deserializer: D) -> std::result::Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    u32::deserialize(deserializer).map(Some)
}

/// The validated YAML frontmatter of a prompt file, holding its tool metadata,
/// optional language version and tool-loop cap, required Packs, argument
/// schema, model role requirements, and listed child prompts.
///
/// Most callers obtain a `Frontmatter` from [`Prompt::frontmatter`](crate::Prompt::frontmatter)
/// after calling [`Prompt::parse`](crate::Prompt::parse), which also checks
/// the opening `---` header and any trailing `yaml` fence, parses the Markdown
/// body, compiles every Lua fence, and loads linked prompts. Deserialize
/// `Frontmatter` directly with `serde` (for example, from standalone YAML text)
/// when you want to inspect only frontmatter without loading a prompt body or
/// calling a [`PromptFinder`](crate::PromptFinder).
///
/// ```text
/// name: summarize
/// description: Summarize notes into bullet points
/// runvil: 0
/// uses: [web]
/// models:
///   strong: { min_context: 100000, thinking: true }
/// ```
///
/// # Accepted Keys
///
/// Parsing rejects any key outside this list, so a misspelled or extra key
/// always fails the parse instead of being ignored:
///
/// - `name` (required): identifier matching `[A-Za-z][A-Za-z0-9_-]{0,63}`.
/// - `description` (required): YAML string; decoded line breaks are preserved.
/// - `title`: optional non-empty, single-line string with no control
///   characters, no U+2028/U+2029 line separators, and no leading or trailing
///   whitespace. Omitted or `null` yields `None`.
/// - `runvil`: optional `u32` Engine major version. Omitting it yields `None`
///   so non-Runvil files can be inspected; explicit `null` is rejected.
/// - `max_tool_iterations`: optional integer in `1..=MAX_TOOL_ITERATIONS`.
///   Omitted or `null` yields `None`.
/// - `uses`: optional list of [`PackRef`] entries (bare Pack id or
///   `vendor/name`). Rejects duplicate [`PackId`](runvil_types::PackId) values
///   across vendors and reserved ids (`adhoc`, `dynamic`, `engine`).
/// - `args`: optional object JSON Schema subset. When omitted, defaults to
///   one optional string argument named `text`.
/// - `models`: optional map from [`ModelRole`] (`default`, `strong`, `small`,
///   `fast`, `creative`) to [`RoleRequirements`]. Rejects duplicate role keys.
/// - `prompts`: optional list of non-empty, unique prompt names that this
///   prompt's Lua may invoke with `execute`.
/// - `annotations`: optional map of MCP behavior hints (`readOnlyHint`,
///   `destructiveHint`, `idempotentHint`, `openWorldHint`), each a boolean or
///   `null`. Rejects unknown or duplicate keys. Omitted, `{}`, and `null`
///   leave all four hints unset rather than filling MCP defaults.
///
/// # Automatic Checks vs. Caller Duties
///
/// Both file parsing and direct [`Deserialize`] enforce the schema, value
/// rules, `uses:` Pack uniqueness and reservation checks, and `prompts:`
/// non-empty uniqueness checks. Neither enforces the supported `runvil:`
/// major version (call [`Prompt::check_version`](crate::Prompt::check_version)
/// before running), checks whether declared Packs are installed, or matches
/// models against [`RoleRequirements`]. Direct [`Deserialize`] also does not
/// look up or load listed `prompts:` entries.
///
/// # Errors
///
/// Direct deserialization returns the deserializer's error with the refusal
/// message and is safe to retry after fixing the YAML. Through
/// [`Prompt::parse`](crate::Prompt::parse), failures return
/// [`ErrorCode::FrontmatterInvalid`](runvil_types::ErrorCode::FrontmatterInvalid)
/// with source coordinates when available, plus
/// [`ErrorFact::Reason`](runvil_types::ErrorFact::Reason) (`pack_duplicate`,
/// `pack_reserved`, `prompt_empty`, `prompt_duplicate`) and
/// [`ErrorFact::Name`](runvil_types::ErrorFact::Name) for refused `uses:` and
/// `prompts:` lists (except `prompt_empty`, which omits `Name`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frontmatter {
    /// The unified tool metadata built from `name`, `title`, `description`,
    /// `args`, and `annotations`.
    tool: Arc<ToolDescriptor>,
    /// The runvil Engine major this file targets, when declared.
    ///
    /// Its presence marks the file as a runvil prompt; `None` means the
    /// file is not one.
    runvil: Option<u32>,
    /// Maximum model rounds one `models.loop` call may start.
    ///
    /// An absent value leaves the runtime's own cap in force. A declared
    /// value is a positive, bounded count: deserialization rejects `0`,
    /// negatives, and values above [`MAX_TOOL_ITERATIONS`], so no invalid
    /// cap can reach execution.
    max_tool_iterations: Option<NonZeroU32>,
    /// Packs the prompt declares, each a bare Pack id or vendor/name, in
    /// declaration order: each is required, and its prelude runs in every
    /// section.
    uses: Vec<PackRef>,
    /// The validation tree. The published JSON Schema lives in `tool`.
    pub(crate) args: args::Node,
    /// The requirements declared per model role.
    models: BTreeMap<ModelRole, RoleRequirements>,
    /// The prompts the prompt lists, which are the ones its Lua may run
    /// with `execute`, each by the name a
    /// [`PromptFinder`](crate::PromptFinder) finds it under, in
    /// declaration order.
    prompts: Vec<String>,
}

impl<'de> Deserialize<'de> for Frontmatter {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        Self::checked(
            RawFrontmatter::deserialize(deserializer)?,
            |_| None,
            |_| None,
        )
        .map_err(serde::de::Error::custom)
    }
}

impl Frontmatter {
    /// File parsing supplies the key lines and keeps the structured refusal
    /// before serde converts it to a diagnostic string.
    fn checked(
        raw: RawFrontmatter,
        line: impl Fn(&str) -> Option<NonZeroU32>,
        role_line: impl Fn(&ModelRole) -> Option<NonZeroU32>,
    ) -> Result<Self> {
        check_distinct_packs(&raw.uses)
            .and_then(|()| check_no_reserved_pack(&raw.uses))
            .map_err(|refusal| error::on_line(refusal, line("uses")))?;
        check_listed_prompts(&raw.prompts)
            .map_err(|refusal| error::on_line(refusal, line(PROMPTS_KEY)))?;
        for (role, req) in &raw.models {
            let declaration = req.declaration(role, "", role_line(role).or_else(|| line("models")));
            declaration.validate().map_err(|issue| {
                error::on_line(
                    runvil_types::make_failure_error(
                        ErrorCode::FrontmatterInvalid,
                        declaration_message(role, issue),
                    ),
                    declaration.line,
                )
            })?;
        }

        let mut tool = ToolDescriptor::new(raw.name, raw.description, raw.args.to_json())
            .with_read_only_hint(raw.annotations.read_only)
            .with_destructive_hint(raw.annotations.destructive)
            .with_idempotent_hint(raw.annotations.idempotent)
            .with_open_world_hint(raw.annotations.open_world);
        if let Some(title) = raw.title {
            tool = tool.with_title(title);
        }
        Ok(Self {
            tool: Arc::new(tool),
            runvil: raw.runvil,
            max_tool_iterations: raw.max_tool_iterations,
            uses: raw.uses,
            args: raw.args,
            models: raw.models,
            prompts: raw.prompts,
        })
    }
}

/// Deserializes the prompt's `name:`, refusing one outside the grammar
/// `[A-Za-z][A-Za-z0-9_-]{0,63}`.
fn prompt_name<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserializer.deserialize_string(NameVisitor)
}

/// The visitor behind [`prompt_name`]. The YAML parser locates only a
/// refusal raised while it visits the value, so the check runs here.
struct NameVisitor;

impl serde::de::Visitor<'_> for NameVisitor {
    type Value = String;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a prompt name")
    }

    fn visit_str<E>(self, name: &str) -> std::result::Result<String, E>
    where
        E: serde::de::Error,
    {
        check_alias(name, "prompt name").map_err(E::custom)?;
        Ok(name.to_owned())
    }
}

/// Deserializes the optional `title:`, refusing text that is empty or all
/// whitespace, that holds a control character or a line break, or that
/// starts or ends with whitespace.
fn title<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserializer.deserialize_option(TitleVisitor)
}

/// The visitor behind [`title`]. The YAML parser locates only a refusal
/// raised while it visits the value, so the check runs here.
struct TitleVisitor;

impl<'de> serde::de::Visitor<'de> for TitleVisitor {
    type Value = Option<String>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a title")
    }

    fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_some<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_string(self)
    }

    fn visit_str<E>(self, title: &str) -> std::result::Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        // U+2028 and U+2029 break a line but are not control characters.
        let breaks = |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}');
        let expected = if title.trim().is_empty() {
            "text that is not empty or all whitespace"
        } else if title.contains(breaks) {
            "one line with no control character"
        } else if title.trim() != title {
            "no leading or trailing whitespace"
        } else {
            return Ok(Some(title.to_owned()));
        };
        Err(E::custom(format!(
            "invalid title {title:?}: expected {expected}"
        )))
    }
}

// `serde(default)` handles an absent key, not an explicit null.
fn annotations<'de, D>(deserializer: D) -> std::result::Result<RawAnnotations, D::Error>
where
    D: serde::Deserializer<'de>,
{
    <Option<RawAnnotations> as Deserialize>::deserialize(deserializer)
        .map(Option::unwrap_or_default)
}

/// The largest explicit `max_tool_iterations` count a prompt may declare in
/// frontmatter.
///
/// Parsing rejects `0`, negative numbers, integers larger than `u32`, and any
/// value greater than this constant, so [`Frontmatter::max_tool_iterations`]
/// only ever yields `None` or a value in `1..=MAX_TOOL_ITERATIONS`. A caller
/// executing the prompt may still apply a lower ceiling at runtime.
pub const MAX_TOOL_ITERATIONS: u32 = 1000;

/// Deserializes the `max_tool_iterations` cap: absent, or a positive count no
/// larger than [`MAX_TOOL_ITERATIONS`].
///
/// Deserialization reads an `i64` so negatives and values above `u32` are
/// rejected instead of wrapped, and rejects `0` so every accepted value is a
/// [`NonZeroU32`] and no invalid cap can reach execution.
fn max_tool_iterations<'de, D>(deserializer: D) -> std::result::Result<Option<NonZeroU32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Some(raw) = <Option<i64> as Deserialize>::deserialize(deserializer)? else {
        return Ok(None);
    };
    if raw <= 0 {
        return Err(serde::de::Error::custom(format!(
            "max_tool_iterations must be a positive integer (>= 1), got {raw}"
        )));
    }
    u32::try_from(raw)
        .ok()
        .and_then(NonZeroU32::new)
        .filter(|v| v.get() <= MAX_TOOL_ITERATIONS)
        .map(Some)
        .ok_or_else(|| {
            serde::de::Error::custom(format!(
                "max_tool_iterations must be <= {MAX_TOOL_ITERATIONS}, got {raw}"
            ))
        })
}

impl Frontmatter {
    /// Returns the prompt's identifier from the required `name:` key.
    ///
    /// Parsing guarantees the string matches `[A-Za-z][A-Za-z0-9_-]{0,63}`, so
    /// it is a valid tool name when publishing the prompt and is the stable
    /// identifier reported in events and errors. Choose [`Frontmatter::title`]
    /// when you want the human-readable display label instead. Returns the
    /// same slice as `self.tool_info().name()`.
    #[must_use]
    pub fn name(&self) -> &str {
        self.tool.name()
    }

    /// Returns the prompt's description from the required `description:` key.
    ///
    /// Line breaks in the decoded YAML string (such as from a literal block
    /// scalar `|`) are preserved verbatim. Returns the same slice as
    /// `self.tool_info().description()`.
    #[must_use]
    pub fn description(&self) -> &str {
        self.tool.description()
    }

    /// Returns the prompt's human-readable display label from the optional
    /// `title:` key, or `None` when omitted or set to `null`.
    ///
    /// Parsing guarantees any `Some` value is non-empty, sits on a single line
    /// with no control characters or U+2028/U+2029 line separators, and has no
    /// leading or trailing whitespace. The Engine never reads `title`; choose
    /// [`Frontmatter::name`] for the identifier used in events and errors.
    /// Returns the same value as `self.tool_info().title()`.
    #[must_use]
    pub fn title(&self) -> Option<&str> {
        self.tool.title()
    }

    /// Returns the Engine major version declared by the optional `runvil:`
    /// key, or `None` when the key is omitted.
    ///
    /// Presence marks the file as a Runvil prompt; omission lets callers
    /// inspect non-Runvil files without a parse error, while an explicit
    /// `null` is rejected during parsing. This accessor does not verify
    /// compatibility with the current build; call
    /// [`Prompt::check_version`](crate::Prompt::check_version) before running
    /// the prompt.
    #[must_use]
    pub fn runvil(&self) -> Option<u32> {
        self.runvil
    }

    /// Returns the prompt's declared cap on model round trips in each
    /// tool-call loop (`models.loop`), or `None` when omitted or set to
    /// `null`.
    ///
    /// Parsing guarantees any `Some` value is in `1..=MAX_TOOL_ITERATIONS`.
    /// When `None`, the caller's default run limit applies. A caller executing
    /// the prompt may still enforce a lower ceiling than the declared value.
    #[must_use]
    pub fn max_tool_iterations(&self) -> Option<NonZeroU32> {
        self.max_tool_iterations
    }

    /// Returns the Pack references declared under `uses:`, in declaration
    /// order, or an empty slice when `uses:` is omitted.
    ///
    /// Every declared Pack is required by the prompt (its prelude installs in
    /// every section VM). Parsing guarantees no two entries share a
    /// [`PackId`](runvil_types::PackId) regardless of vendor and no entry uses
    /// a reserved id (`adhoc`, `dynamic`, or `engine`). Parsing does not check
    /// whether the Packs are installed; the caller verifies availability
    /// before running.
    #[must_use]
    pub fn uses(&self) -> &[PackRef] {
        &self.uses
    }

    /// Returns every role declared under `models:` in this prompt file,
    /// ordered lexicographically by role name.
    #[must_use]
    pub fn models(&self) -> &BTreeMap<ModelRole, RoleRequirements> {
        &self.models
    }

    /// Returns the [`RoleRequirements`] declared under `models:` for `role`,
    /// or `None` when the prompt does not list that role.
    ///
    /// An empty role entry such as `writer: {}` still returns `Some` with all
    /// constraint accessors returning `None`. Parsing accepts lowercase
    /// `[a-z][a-z0-9_-]{0,63}` role names and rejects duplicates and unknown
    /// fields. For merged graph-wide requirements across linked prompts, use
    /// [`Prompt::model_requirements`](crate::Prompt::model_requirements).
    #[must_use]
    pub fn role_requirements(&self, role: &str) -> Option<&RoleRequirements> {
        self.models.get(role)
    }

    /// Returns the prompt names listed under `prompts:`, in declaration order,
    /// or an empty slice when `prompts:` is omitted.
    ///
    /// Each entry is the name a [`PromptFinder`](crate::PromptFinder) resolves
    /// it under; these are the only prompts this prompt's Lua may run with
    /// `execute`. Parsing guarantees every entry is non-empty and unique. When
    /// loaded through [`Prompt::parse`](crate::Prompt::parse), reachable
    /// entries are fetched and compiled transitively; direct [`Deserialize`]
    /// checks only emptiness and uniqueness without resolving the names.
    #[must_use]
    pub fn prompts(&self) -> &[String] {
        &self.prompts
    }

    /// Returns the unified [`ToolDescriptor`] built from the prompt's `name`,
    /// `title`, `description`, `args`, and `annotations` declarations.
    ///
    /// Reach for this when publishing the prompt as a tool or reading all tool
    /// metadata together, including the `args` schema as JSON Schema via
    /// [`ToolDescriptor::input_schema`] and the four optional MCP behavior
    /// hints (`readOnlyHint`, `destructiveHint`, `idempotentHint`,
    /// `openWorldHint`). For individual scalar fields, prefer
    /// [`Frontmatter::name`], [`Frontmatter::title`], and
    /// [`Frontmatter::description`], which forward to this descriptor.
    ///
    /// A prompt that omits `args:` accepts one optional string named `text`.
    /// Omitted or `null` hints remain `None` rather than receiving MCP
    /// defaults (since `destructiveHint` and `openWorldHint` default to `true`
    /// in MCP), and all hint combinations are preserved verbatim even though
    /// write hints have no meaning when `readOnlyHint` is `true`. The Engine
    /// never reads `title` or `annotations`.
    #[must_use]
    pub fn tool_info(&self) -> &Arc<ToolDescriptor> {
        &self.tool
    }
}

/// A trailing column-0 `yaml` frontmatter fence stripped from the end of a
/// prompt body.
#[derive(Debug, Clone, Copy)]
struct TailYaml<'a> {
    /// The raw YAML lines inside the fence, excluding both fence lines.
    yaml: &'a str,
    /// The 1-based file line of the first line inside `yaml`.
    content_line: u32,
}

/// The YAML segment(s) extracted by [`split_frontmatter`].
#[derive(Debug)]
enum FrontmatterYaml<'a> {
    /// Only the opening `---` ... `---` header is present.
    Top(&'a str),
    /// Only a trailing `yaml` fence at the end of the file is present.
    Tail(TailYaml<'a>),
    /// Both an opening `---` ... `---` header and a trailing `yaml` fence are
    /// present; the tail is logically appended to the header.
    Both { top: &'a str, tail: TailYaml<'a> },
}

/// A prompt file split at its frontmatter by [`split_frontmatter`].
#[derive(Debug)]
pub(crate) struct SplitSource<'a> {
    /// The YAML segment(s) to assemble and decode, with file-aligned lines.
    yaml: FrontmatterYaml<'a>,
    /// The markdown body between the opening `---` header (if any) and the
    /// trailing `yaml` fence (if any).
    pub(crate) body: &'a str,
    /// The number of lines consumed by the opening `---` header (both `---`
    /// delimiters and everything between them), or `0` when omitted.
    pub(crate) frontmatter_lines: u32,
    /// The file line of each top-level key that exactly one YAML line
    /// declares, by the key's name.
    pub(crate) key_lines: BTreeMap<String, NonZeroU32>,
    /// The first and second file lines of each top-level key declared more
    /// than once at column 0, used to report both locations on duplicate-field
    /// decode errors.
    duplicate_key_lines: BTreeMap<String, (NonZeroU32, NonZeroU32)>,
    /// The file line of each role entry inside `models:`, populated after
    /// frontmatter YAML decodes cleanly.
    pub(crate) model_key_lines: BTreeMap<ModelRole, NonZeroU32>,
}

impl SplitSource<'_> {
    /// Materialize shared section text only after the header has passed validation.
    pub(crate) fn shared_body(&self) -> Arc<str> {
        let body = normalize(self.body);
        Arc::from(body.strip_suffix('\n').unwrap_or(&body))
    }
}

/// Include the whole line ending, treating CRLF as a single break.
fn first_line(input: &str) -> &str {
    let Some(end) = input.find(['\r', '\n']) else {
        return input;
    };
    let width = if input[end..].starts_with("\r\n") {
        2
    } else {
        1
    };
    &input[..end + width]
}

fn normalize(input: &str) -> Cow<'_, str> {
    if input.contains('\r') {
        let mut out = String::with_capacity(input.len());
        let mut rest = input;
        while let Some(cr) = rest.find('\r') {
            out.push_str(&rest[..cr]);
            out.push('\n');
            rest = &rest[cr + 1..];
            if let Some(after_lf) = rest.strip_prefix('\n') {
                rest = after_lf;
            }
        }
        out.push_str(rest);
        Cow::Owned(out)
    } else {
        Cow::Borrowed(input)
    }
}

/// Splits a file into its YAML frontmatter and its markdown body, decodes
/// [`Frontmatter`], and checks its `uses:` and `prompts:` lists.
pub(crate) fn parse_frontmatter(input: &str) -> Result<(Frontmatter, SplitSource<'_>)> {
    let mut split = split_frontmatter(input)?;
    let yaml = assemble_yaml(&split)?;
    let options = serde_saphyr::options! {
        duplicate_keys: serde_saphyr::DuplicateKeyPolicy::PassThrough,
        merge_keys: serde_saphyr::MergeKeyPolicy::AsOrdinary,
        non_finite_float_policy: serde_saphyr::NonFiniteFloatPolicy::PassThrough,
        leading_zero_numbers_as_strings: true,
        with_snippet: false,
        strict_booleans: true,
        allow_numeric_underscores: false,
        lowercase_radix_prefixes_only: true,
        null_as_string: true,
    };
    let mut track = serde_path_to_error::Track::new();
    let raw: RawFrontmatter =
        serde_saphyr::with_deserializer_from_str_with_options(&yaml, options, |de| {
            RawFrontmatter::deserialize(serde_path_to_error::Deserializer::new(de, &mut track))
        })
        .map_err(|cause| {
            let path = track.path().to_string();
            if path == "."
                && let Some(key) = top_level_duplicate_field(&cause)
                && let Some(&(first, second)) = split.duplicate_key_lines.get(&key)
            {
                error::make_duplicate_key_error(&key, first, second)
            } else {
                error::make_frontmatter_decode_error(&cause, &path, &yaml)
            }
        })?;
    if !raw.models.is_empty() {
        split.model_key_lines = scan_model_key_lines(&yaml, split.key_lines.get("models").copied());
    }
    let frontmatter = Frontmatter::checked(
        raw,
        |key| split.key_lines.get(key).copied(),
        |role| split.model_key_lines.get(role).copied(),
    )?;
    Ok((frontmatter, split))
}

/// Builds a normalized YAML document whose 1-based line numbers match the
/// prompt file across both the opening header and any trailing `yaml` fence.
fn assemble_yaml<'a>(split: &SplitSource<'a>) -> Result<Cow<'a, str>> {
    match split.yaml {
        FrontmatterYaml::Top(top) => Ok(normalize(top)),
        FrontmatterYaml::Tail(tail) => {
            let pad = usize::try_from(tail.content_line - 1).map_err(|_| {
                error::make_internal_error("parser: frontmatter line count exceeded usize range")
            })?;
            let tail_norm = normalize(tail.yaml);
            let mut combined = String::with_capacity(pad + tail_norm.len());
            combined.extend(std::iter::repeat_n('\n', pad));
            combined.push_str(&tail_norm);
            Ok(Cow::Owned(combined))
        }
        FrontmatterYaml::Both { top, tail } => {
            let top_norm = normalize(top);
            let tail_norm = normalize(tail.yaml);
            // `top_norm` ends on the closing `---` line (`frontmatter_lines`).
            // Writing a column-0 `#` comment on that line terminates any `|+`
            // keep-chomping block scalar from the header so it cannot absorb
            // the blank padding lines that align `tail_norm` to its file line.
            let after_close = crate::sections::line_add(split.frontmatter_lines, 1)?;
            let gap = tail.content_line.checked_sub(after_close).ok_or_else(|| {
                error::make_internal_error("parser: trailing yaml line preceded top frontmatter")
            })?;
            let gap = usize::try_from(gap).map_err(|_| {
                error::make_internal_error("parser: frontmatter line gap exceeded usize range")
            })?;
            let mut combined = String::with_capacity(top_norm.len() + 2 + gap + tail_norm.len());
            combined.push_str(&top_norm);
            combined.push_str("#\n");
            combined.extend(std::iter::repeat_n('\n', gap));
            combined.push_str(&tail_norm);
            Ok(Cow::Owned(combined))
        }
    }
}

/// Splits a file into its YAML frontmatter (an optional opening `---` header
/// and/or a trailing column-0 `yaml` fence) and its markdown body, and finds
/// the file line of each uniquely declared top-level key.
pub(crate) fn split_frontmatter(input: &str) -> Result<SplitSource<'_>> {
    let stripped = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut declared: BTreeMap<&str, KeyOccurrence> = BTreeMap::new();

    let (top_yaml, raw_body, frontmatter_lines) = if first_line(stripped).trim() == "---" {
        let first = first_line(stripped);
        let yaml_start = first.len();
        let mut end = yaml_start;
        let mut yaml_end = yaml_start;
        let mut closed = false;
        let mut line_count: u32 = 1;
        while end < stripped.len() {
            let raw_line = first_line(&stripped[end..]);
            let line_start = end;
            end += raw_line.len();
            line_count = crate::sections::line_add(line_count, 1)?;
            let line = raw_line.trim_end_matches(['\r', '\n']);
            if line.trim_end() == "---" {
                yaml_end = line_start;
                closed = true;
                break;
            }
            record_key_line(line, line_count, &mut declared);
        }
        if !closed {
            return Err(error::on_line(
                runvil_types::make_failure_error(
                    ErrorCode::FrontmatterInvalid,
                    "frontmatter was not closed with ---",
                ),
                Some(NonZeroU32::MIN),
            ));
        }
        // Keep one byte of the opening line ending for YAML file coordinates.
        // CRLF leaves its LF, and a lone CR becomes LF during normalization.
        let parser_start = yaml_start - 1;
        (
            Some(&stripped[parser_start..yaml_end]),
            &stripped[end..],
            line_count,
        )
    } else {
        (None, stripped, 0)
    };

    let (body, tail_yaml) = extract_tail_yaml(raw_body, frontmatter_lines)?;
    if let Some(tail) = tail_yaml {
        record_declared_keys(tail.yaml, tail.content_line, &mut declared)?;
    }

    let yaml = match (top_yaml, tail_yaml) {
        (Some(top), None) => FrontmatterYaml::Top(top),
        (None, Some(tail)) => FrontmatterYaml::Tail(tail),
        (Some(top), Some(tail)) => FrontmatterYaml::Both { top, tail },
        (None, None) => {
            return Err(error::on_line(
                runvil_types::make_failure_error(
                    ErrorCode::FrontmatterInvalid,
                    "file must begin with a --- frontmatter delimiter or end with a ```yaml fence",
                ),
                Some(NonZeroU32::MIN),
            ));
        }
    };

    let mut key_lines = BTreeMap::new();
    let mut duplicate_key_lines = BTreeMap::new();
    for (key, occ) in declared {
        match occ {
            KeyOccurrence::Once(line) => {
                key_lines.insert(key.to_owned(), line);
            }
            KeyOccurrence::Duplicate { first, second } => {
                duplicate_key_lines.insert(key.to_owned(), (first, second));
            }
        }
    }
    Ok(SplitSource {
        yaml,
        body,
        frontmatter_lines,
        key_lines,
        duplicate_key_lines,
        model_key_lines: BTreeMap::new(),
    })
}

/// Checks whether the final top-level Markdown element of `raw_body` is a
/// strict column-0 `yaml` fence with nothing after it (no thematic break,
/// prose, or link reference definition), stripping it from the body when so.
fn extract_tail_yaml(
    raw_body: &str,
    frontmatter_lines: u32,
) -> Result<(&str, Option<TailYaml<'_>>)> {
    enum LastTopLevel {
        None,
        Other,
        YamlFence(Range<usize>),
    }

    // Fast path: a strict column-0 `yaml` opener always contains this exact
    // ASCII substring regardless of line ending style.
    if !raw_body.contains("```yaml") {
        return Ok((raw_body, None));
    }

    let normalized = normalize(raw_body);
    let norm: &str = &normalized;
    let mut depth: usize = 0;
    let mut last = LastTopLevel::None;

    for (event, range) in Parser::new_ext(norm, Options::empty()).into_offset_iter() {
        match event {
            Event::Start(tag) => {
                if depth == 0 {
                    last = match tag {
                        Tag::CodeBlock(CodeBlockKind::Fenced(label))
                            if label.as_ref() == "yaml" =>
                        {
                            LastTopLevel::YamlFence(range)
                        }
                        _ => LastTopLevel::Other,
                    };
                }
                depth += 1;
            }
            Event::End(_) => {
                depth = depth.saturating_sub(1);
            }
            _ if depth == 0 => {
                last = LastTopLevel::Other;
            }
            _ => {}
        }
    }

    let LastTopLevel::YamlFence(range) = last else {
        return Ok((raw_body, None));
    };
    // Any non-whitespace after the fence (for example, a link reference
    // definition, which emits no CommonMark event) means the fence is not
    // the final piece of the prompt.
    if !norm[range.end..].trim().is_empty() {
        return Ok((raw_body, None));
    }

    let line_start = norm[..range.start]
        .rfind('\n')
        .map_or(0, |newline| newline + 1);
    let extent = line_start..range.end;
    let opening = fence::line_at(norm, extent.start);
    if &norm[opening.clone()] != "```yaml" {
        return Ok((raw_body, None));
    }

    let Some(closing) = fence::closing_line(norm, extent) else {
        return Err(error::make_failure_at_error(
            ErrorCode::FrontmatterInvalid,
            "trailing yaml frontmatter fence was not closed with ```",
            norm,
            opening,
            frontmatter_lines,
        ));
    };
    if &norm[closing.clone()] != "```" {
        return Err(error::make_failure_at_error(
            ErrorCode::FrontmatterInvalid,
            "trailing yaml frontmatter fence closing line must be exactly ```",
            norm,
            closing,
            frontmatter_lines,
        ));
    }

    let open_body_line_idx = norm[..line_start].matches('\n').count();
    let open_body_line_u32 = u32::try_from(open_body_line_idx)
        .map_err(|_| error::make_internal_error("parser: newline count exceeded u32 range"))?;
    let open_body_line = crate::sections::line_add(open_body_line_u32, 1)?;
    let open_file_line = crate::sections::line_add(frontmatter_lines, open_body_line)?;
    let content_line = crate::sections::line_add(open_file_line, 1)?;

    // Content lines sit strictly between the opening line's `\n` and `closing.start`.
    let content_start = opening.end + 1;
    let content_line_count = norm
        .get(content_start..closing.start)
        .ok_or_else(|| error::make_internal_error("parser: trailing yaml fence bounds broken"))?
        .matches('\n')
        .count();

    // Map normalized line indices back onto `raw_body` so `SplitSource::body`
    // and `TailYaml::yaml` borrow directly from `input` under LF, CRLF, and CR.
    let raw_open_start = skip_raw_lines(raw_body, open_body_line_idx);
    let raw_open_line = first_line(&raw_body[raw_open_start..]);
    let raw_content_start = raw_open_start + raw_open_line.len();
    let raw_content_end =
        raw_content_start + skip_raw_lines(&raw_body[raw_content_start..], content_line_count);

    Ok((
        &raw_body[..raw_open_start],
        Some(TailYaml {
            yaml: &raw_body[raw_content_start..raw_content_end],
            content_line,
        }),
    ))
}

fn skip_raw_lines(input: &str, count: usize) -> usize {
    let mut offset = 0;
    for _ in 0..count {
        offset += first_line(&input[offset..]).len();
    }
    offset
}

#[derive(Clone, Copy, Debug)]
enum KeyOccurrence {
    Once(NonZeroU32),
    Duplicate {
        first: NonZeroU32,
        second: NonZeroU32,
    },
}

fn record_key_line<'a>(
    line: &'a str,
    line_num: u32,
    declared: &mut BTreeMap<&'a str, KeyOccurrence>,
) {
    let Some(line_nz) = NonZeroU32::new(line_num) else {
        return;
    };
    if let Some(key) = declared_key(line) {
        declared
            .entry(key)
            .and_modify(|occ| {
                if let KeyOccurrence::Once(first) = *occ {
                    *occ = KeyOccurrence::Duplicate {
                        first,
                        second: line_nz,
                    };
                }
            })
            .or_insert(KeyOccurrence::Once(line_nz));
    }
}

fn record_declared_keys<'a>(
    raw_yaml: &'a str,
    first_line_num: u32,
    declared: &mut BTreeMap<&'a str, KeyOccurrence>,
) -> Result<()> {
    let mut offset = 0;
    let mut line_num = first_line_num;
    while offset < raw_yaml.len() {
        let raw_line = first_line(&raw_yaml[offset..]);
        offset += raw_line.len();
        let line = raw_line.trim_end_matches(['\r', '\n']);
        record_key_line(line, line_num, declared);
        if offset < raw_yaml.len() {
            line_num = crate::sections::line_add(line_num, 1)?;
        }
    }
    Ok(())
}

/// Extracts the field name when `serde_saphyr` reports a top-level
/// `duplicate field \`<key>\`` error (no nested path prefix).
fn top_level_duplicate_field(cause: &serde_saphyr::Error) -> Option<String> {
    let text = cause.to_string();
    let rest = text.strip_prefix("duplicate field `")?;
    let end = rest.find('`')?;
    Some(rest[..end].to_owned())
}

pub(crate) fn declaration_message(
    role: &ModelRole,
    issue: runvil_models::InvalidDeclaration,
) -> String {
    use runvil_models::InvalidDeclaration;
    match issue {
        InvalidDeclaration::DefaultList => {
            "invalid frontmatter: role `default` must be scalar; remove `multiple: true`".to_owned()
        }
        InvalidDeclaration::ScalarBounds => format!(
            "invalid frontmatter: role `{role}` requires `multiple: true` to set `min` or `max`"
        ),
        InvalidDeclaration::ReversedBounds(min, max) => {
            format!("invalid frontmatter: role `{role}` has effective min {min} above max {max}")
        }
        InvalidDeclaration::ListFallback => {
            format!("invalid frontmatter: list role `{role}` cannot declare a fallback")
        }
        InvalidDeclaration::DefaultFallback(target) => {
            format!("invalid frontmatter: role `default` cannot declare fallback `{target}`")
        }
        InvalidDeclaration::SelfReference => {
            format!("invalid frontmatter: role `{role}` cannot declare itself as fallback")
        }
    }
}

fn parse_role_name(key: &str) -> Option<ModelRole> {
    ModelRole::new(key).ok()
}

/// Extracts the key and remainder after `:` from a single YAML mapping entry
/// slice (`plain`, `'single'`, or `"double"` quoted).
fn split_mapping_entry(slice: &str) -> Option<(&str, &str)> {
    let first = slice.chars().next()?;
    let (key, after_key, quoted) = match first {
        '"' | '\'' => {
            let (k, r) = slice[1..].split_once(first)?;
            (k, r, true)
        }
        _ if first.is_whitespace() || "#-?:,[]{}&*!|>%@`".contains(first) => return None,
        _ => {
            let ends = |rest: &str| rest.is_empty() || rest.starts_with([' ', '\t']);
            let (colon, _) = slice
                .match_indices(':')
                .find(|&(at, _)| ends(&slice[at + 1..]))?;
            (
                slice[..colon].trim_end_matches([' ', '\t']),
                &slice[colon..],
                false,
            )
        }
    };
    let rest = after_key
        .trim_start_matches([' ', '\t'])
        .strip_prefix(':')?;
    if !quoted && !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return None;
    }
    Some((key, rest))
}

/// Scans validated normalized YAML (whose 1-based line numbers match the
/// prompt file) for the line declaring each role key under `models:`.
fn scan_model_key_lines(
    yaml: &str,
    models_line: Option<NonZeroU32>,
) -> BTreeMap<ModelRole, NonZeroU32> {
    let mut out = BTreeMap::new();
    let Some(models_line) = models_line else {
        return out;
    };
    let target = models_line.get();
    let mut offset = 0usize;
    let mut line_num = 1u32;
    while line_num < target && offset < yaml.len() {
        let len = yaml[offset..]
            .find('\n')
            .map_or(yaml.len() - offset, |i| i + 1);
        offset += len;
        line_num += 1;
    }
    if offset >= yaml.len() {
        return out;
    }
    let first_end = yaml[offset..].find('\n').map_or(yaml.len(), |i| offset + i);
    let first_line_text = &yaml[offset..first_end];
    let Some((_, after_colon)) = split_mapping_entry(first_line_text) else {
        return out;
    };
    let mut inline = after_colon.trim_start_matches([' ', '\t']);
    if let Some(after_anchor) = inline.strip_prefix('&') {
        let end = after_anchor.find([' ', '\t']).unwrap_or(after_anchor.len());
        inline = after_anchor[end..].trim_start_matches([' ', '\t']);
    }
    if inline.starts_with('{') {
        let flow_start = first_end - inline.len();
        scan_flow_model_keys(&yaml[flow_start..], target, &mut out);
        return out;
    }
    if !inline.is_empty() && !inline.starts_with('#') {
        return out;
    }
    // Advance into the lines following `models:`.
    let mut pos = if first_end < yaml.len() {
        first_end + 1
    } else {
        return out;
    };
    let mut cur_line = target.saturating_add(1);
    let mut role_indent: Option<usize> = None;
    while pos < yaml.len() {
        let end = yaml[pos..].find('\n').map_or(yaml.len(), |i| pos + i);
        let line = &yaml[pos..end];
        let trimmed = line.trim_start_matches(' ');
        if trimmed.is_empty() || trimmed.starts_with('#') {
            pos = if end < yaml.len() {
                end + 1
            } else {
                yaml.len()
            };
            cur_line = cur_line.saturating_add(1);
            continue;
        }
        let indent = line.len() - trimmed.len();
        let expected = if let Some(expected) = role_indent {
            expected
        } else {
            if indent == 0 {
                break;
            }
            if trimmed.starts_with('{') {
                let flow_start = pos + indent;
                scan_flow_model_keys(&yaml[flow_start..], cur_line, &mut out);
                return out;
            }
            role_indent = Some(indent);
            indent
        };
        if indent < expected {
            break;
        }
        if indent == expected
            && let Some((key, _)) = split_mapping_entry(trimmed)
            && let Some(role) = parse_role_name(key)
            && let Some(nz) = NonZeroU32::new(cur_line)
        {
            out.entry(role).or_insert(nz);
        }
        pos = if end < yaml.len() {
            end + 1
        } else {
            yaml.len()
        };
        cur_line = cur_line.saturating_add(1);
    }
    out
}

/// Scans a flow mapping starting at `{` for top-level role keys and their
/// 1-based file line numbers.
fn scan_flow_model_keys(text: &str, start_line: u32, out: &mut BTreeMap<ModelRole, NonZeroU32>) {
    let bytes = text.as_bytes();
    if bytes.first() != Some(&b'{') {
        return;
    }
    let mut i = 1usize;
    let mut line = start_line;
    let mut depth = 1usize;
    let mut expect_key = true;
    while i < bytes.len() && depth > 0 {
        match bytes[i] {
            b' ' | b'\t' | b'\r' => i += 1,
            b'\n' => {
                line = line.saturating_add(1);
                i += 1;
            }
            b'#' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'{' | b'[' => {
                depth += 1;
                expect_key = false;
                i += 1;
            }
            b'}' | b']' => {
                depth -= 1;
                expect_key = false;
                i += 1;
            }
            b',' => {
                if depth == 1 {
                    expect_key = true;
                }
                i += 1;
            }
            b':' => {
                if depth == 1 {
                    expect_key = false;
                }
                i += 1;
            }
            b'\'' | b'"' => {
                let quote = bytes[i];
                let key_line = line;
                i += 1;
                let content_start = i;
                while i < bytes.len() {
                    if quote == b'"' && bytes[i] == b'\\' {
                        i = (i + 2).min(bytes.len());
                        continue;
                    }
                    if quote == b'\'' && bytes[i] == b'\'' && bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'\n' {
                        line = line.saturating_add(1);
                    }
                    if bytes[i] == quote {
                        break;
                    }
                    i += 1;
                }
                let raw = &text[content_start..i];
                if i < bytes.len() {
                    i += 1;
                }
                if depth == 1 && expect_key {
                    if let Some(role) = parse_role_name(raw)
                        && let Some(nz) = NonZeroU32::new(key_line)
                    {
                        out.entry(role).or_insert(nz);
                    }
                    expect_key = false;
                }
            }
            _ => {
                let key_line = line;
                let start = i;
                while i < bytes.len()
                    && !matches!(
                        bytes[i],
                        b':' | b',' | b'{' | b'}' | b'[' | b']' | b'\n' | b'\r' | b'#'
                    )
                {
                    i += 1;
                }
                if depth == 1 && expect_key {
                    let key = text[start..i].trim();
                    if let Some(role) = parse_role_name(key)
                        && let Some(nz) = NonZeroU32::new(key_line)
                    {
                        out.entry(role).or_insert(nz);
                    }
                    expect_key = false;
                }
            }
        }
    }
}

/// Returns the top-level key `line` declares, as [`parse_frontmatter`] reads
/// a declaration.
fn declared_key(line: &str) -> Option<&str> {
    let ends = |rest: &str| rest.is_empty() || rest.starts_with([' ', '\t']);
    let first = line.chars().next()?;
    let (key, rest) = match first {
        '"' | '\'' => line[1..].split_once(first)?,
        _ if first.is_whitespace() || "#-?:,[]{}&*!|>%@`".contains(first) => return None,
        _ => {
            let (colon, _) = line
                .match_indices(':')
                .find(|&(at, _)| ends(&line[at + 1..]))?;
            (line[..colon].trim_end_matches([' ', '\t']), &line[colon..])
        }
    };
    let rest = rest.trim_start_matches([' ', '\t']).strip_prefix(':')?;
    ends(rest).then_some(key)
}

/// Refuses a `uses:` list that names one Pack id twice, whatever the
/// vendors, because a run holds one Pack per Pack id.
fn check_distinct_packs(packs: &[PackRef]) -> Result<()> {
    let mut seen = BTreeSet::new();
    match packs.iter().find(|pack| !seen.insert(pack.id())) {
        Some(pack) => Err(error::make_pack_refusal_error(
            "pack_duplicate",
            pack.id(),
            format!(
                "invalid frontmatter: Pack id {} is declared more than once under uses",
                pack.id()
            ),
        )),
        None => Ok(()),
    }
}

/// Refuses a `uses:` list that names a reserved Pack id, such as `adhoc`,
/// whatever the vendor, because the Engine holds the tools under it.
fn check_no_reserved_pack(packs: &[PackRef]) -> Result<()> {
    match packs
        .iter()
        .find(|pack| runvil_types::is_reserved_pack_id(pack.id()))
    {
        Some(pack) => Err(error::make_pack_refusal_error(
            "pack_reserved",
            pack.id(),
            format!(
                "invalid frontmatter: Pack id {} is reserved by the Engine and is never declared \
                 under uses",
                pack.id()
            ),
        )),
        None => Ok(()),
    }
}

/// Refuses a `prompts:` list that holds an empty entry or names one prompt
/// twice, because each entry is the one name a finder finds a prompt
/// under.
fn check_listed_prompts(names: &[String]) -> Result<()> {
    let mut seen = BTreeSet::new();
    for name in names {
        if name.is_empty() {
            return Err(error::make_prompts_refusal_error(
                "prompt_empty",
                None,
                "invalid frontmatter: a prompts entry must not be empty".to_owned(),
            ));
        }
        if !seen.insert(name) {
            return Err(error::make_prompts_refusal_error(
                "prompt_duplicate",
                Some(name),
                format!(
                    "invalid frontmatter: prompt {name} is listed more than once under prompts"
                ),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "frontmatter-tests.rs"]
mod tests;
