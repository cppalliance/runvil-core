//! Splits a prompt's YAML frontmatter from its body and models what it declares.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;

use runvil_engine_types::packs::PackRef;
use runvil_types::{ErrorCode, ModelRole, ToolDescriptor};
use serde::Deserialize;

use crate::args::{check_alias, deserialize_contract_map};
use crate::{Result, args, error};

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

/// The requirements a prompt puts on one model role.
///
/// `min_context` is the smallest context window, in tokens, the model that
/// fills the role may have. `thinking: true` requires a model that can think
/// and turns thinking on for the role's requests, and `thinking: false`
/// requires a model that can run without thinking and turns it off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleRequirements {
    /// The minimum context window in tokens.
    #[serde(default)]
    min_context: Option<NonZeroU32>,
    /// The thinking requirement.
    #[serde(default)]
    thinking: Option<bool>,
}

impl RoleRequirements {
    /// Returns the minimum context window in tokens, when declared.
    #[must_use]
    pub fn min_context(&self) -> Option<NonZeroU32> {
        self.min_context
    }

    /// Returns the thinking requirement, when declared: `Some(true)` for a
    /// model that can think, `Some(false)` for one that can run without
    /// thinking.
    #[must_use]
    pub fn thinking(&self) -> Option<bool> {
        self.thinking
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

/// The parsed frontmatter of a prompt file.
///
/// Parsing accepts only the keys this schema defines. Any other key, such as
/// a misspelled or extra one, is a prompt authoring error and fails the parse.
/// Direct deserialization checks the same Pack ids and listed prompt
/// names as file parsing.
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
        Self::checked(RawFrontmatter::deserialize(deserializer)?, |_| None)
            .map_err(serde::de::Error::custom)
    }
}

impl Frontmatter {
    /// File parsing supplies the key lines and keeps the structured refusal
    /// before serde converts it to a diagnostic string.
    fn checked(raw: RawFrontmatter, line: impl Fn(&str) -> Option<NonZeroU32>) -> Result<Self> {
        check_distinct_packs(&raw.uses)
            .and_then(|()| check_no_reserved_pack(&raw.uses))
            .map_err(|refusal| error::on_line(refusal, line("uses")))?;
        check_listed_prompts(&raw.prompts)
            .map_err(|refusal| error::on_line(refusal, line(PROMPTS_KEY)))?;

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

/// The largest explicit `max_tool_iterations` a prompt may declare.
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
    /// Returns the prompt's identifier, read from the `name:` key.
    ///
    /// The name follows the grammar `[A-Za-z][A-Za-z0-9_-]{0,63}`, so it
    /// is a valid name for publishing the prompt as a tool.
    #[must_use]
    pub fn name(&self) -> &str {
        self.tool.name()
    }

    /// Returns the prompt's description, including line breaks in the decoded YAML string.
    #[must_use]
    pub fn description(&self) -> &str {
        self.tool.description()
    }

    /// Returns the prompt's human-readable display name, read from the
    /// `title:` key, or `None` when the prompt leaves it out.
    ///
    /// The title is non-empty, unpadded text on one line, with no control
    /// characters. [`Frontmatter::name`] stays the identifier that events
    /// and errors use.
    #[must_use]
    pub fn title(&self) -> Option<&str> {
        self.tool.title()
    }

    /// Returns the Engine major version that the `runvil:` key declares,
    /// when present.
    #[must_use]
    pub fn runvil(&self) -> Option<u32> {
        self.runvil
    }

    /// Returns the declared cap on model round trips in each section's
    /// tool-call loop.
    ///
    /// Returns `None` when the prompt omits the cap, so the caller's default
    /// applies.
    #[must_use]
    pub fn max_tool_iterations(&self) -> Option<NonZeroU32> {
        self.max_tool_iterations
    }

    /// Returns the `uses:` entries, in declaration order.
    ///
    /// Every declared Pack is required, and no two entries share a Pack
    /// id.
    #[must_use]
    pub fn uses(&self) -> &[PackRef] {
        &self.uses
    }

    /// Returns the requirements the prompt declares for `role`, or `None`
    /// when it does not name the role.
    #[must_use]
    pub fn role_requirements(&self, role: ModelRole) -> Option<&RoleRequirements> {
        self.models.get(&role)
    }

    /// Returns the `prompts:` entries, in declaration order: the name of
    /// each prompt this one lists, as a
    /// [`PromptFinder`](crate::PromptFinder) finds it. The prompt's Lua
    /// may run each of them with `execute`, and no other prompt.
    ///
    /// No entry is empty, and no two entries are the same name.
    #[must_use]
    pub fn prompts(&self) -> &[String] {
        &self.prompts
    }

    /// Returns the unified [`ToolDescriptor`] built from the prompt's `name`,
    /// `title`, `description`, `args`, and `annotations` declarations.
    /// [`ToolDescriptor::input_schema`] gives the argument declaration as JSON
    /// Schema. A prompt without `args` accepts one optional string named `text`.
    #[must_use]
    pub fn tool_info(&self) -> &Arc<ToolDescriptor> {
        &self.tool
    }
}

/// A prompt file split at its frontmatter by [`split_frontmatter`].
#[derive(Debug)]
pub(crate) struct SplitSource<'a> {
    /// The opening newline and YAML text, so line numbers match the file.
    yaml: &'a str,
    /// The markdown body after the closing `---` line.
    pub(crate) body: &'a str,
    /// The number of lines consumed by the frontmatter block (both `---`
    /// delimiters and everything between them).
    pub(crate) frontmatter_lines: u32,
    /// The file line of each top-level key that exactly one YAML line
    /// declares, by the key's name.
    pub(crate) key_lines: BTreeMap<String, NonZeroU32>,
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
    let split = split_frontmatter(input)?;
    let raw = serde_yaml_ng::from_str(&normalize(split.yaml))
        .map_err(|cause| error::make_frontmatter_decode_error(&cause))?;
    let frontmatter = Frontmatter::checked(raw, |key| split.key_lines.get(key).copied())?;
    Ok((frontmatter, split))
}

/// Splits a file into its YAML frontmatter and its markdown body, and finds
/// the line of each top-level key.
pub(crate) fn split_frontmatter(input: &str) -> Result<SplitSource<'_>> {
    let stripped = input.strip_prefix('\u{feff}').unwrap_or(input);
    let first = first_line(stripped);
    if first.trim() != "---" {
        return Err(error::on_line(
            runvil_types::make_failure_error(
                ErrorCode::FrontmatterInvalid,
                "file must begin with a --- frontmatter delimiter",
            ),
            Some(NonZeroU32::MIN),
        ));
    }
    let yaml_start = first.len();
    let mut end = yaml_start;
    let mut yaml_end = yaml_start;
    let mut closed = false;
    let mut line_count: u32 = 1;
    let mut declared: BTreeMap<&str, Option<NonZeroU32>> = BTreeMap::new();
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
        if let Some(key) = declared_key(line) {
            declared
                .entry(key)
                .and_modify(|first| *first = None)
                .or_insert(NonZeroU32::new(line_count));
        }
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
    let key_lines: BTreeMap<String, NonZeroU32> = declared
        .into_iter()
        .filter_map(|(key, line)| Some((key.to_owned(), line?)))
        .collect();
    // Keep one byte of the opening line ending for YAML file coordinates.
    // CRLF leaves its LF, and a lone CR becomes LF during normalization.
    let parser_start = yaml_start - 1;
    let yaml = &stripped[parser_start..yaml_end];
    let body = &stripped[end..];
    Ok(SplitSource {
        yaml,
        body,
        frontmatter_lines: line_count,
        key_lines,
    })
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
