//! Static prompt signature inspection (`describe`) with zero credentials,
//! zero Plugin loading, zero provider discovery, and zero trial inputs.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use runvil_harness::Prompt;
use runvil_harness::prompt::ModelCapability;
use runvil_types::{Error, ModelRole};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{HostFailure, Origin, Workspace, enrich_parse_error, parse_failure, workspace};
use crate::prompts::AgentPromptFinder;
use crate::redact::Redactor;

/// Inputs selecting one prompt file, workspace prompt, or inline Markdown
/// document for [`describe_prompt`].
#[derive(Debug, Clone)]
pub struct DescribeRequest {
    /// Source of the prompt text (`File`, `Source`, `Directory`, or `Workspace`).
    pub origin: Origin,
    /// File path (for `Origin::File`) or exact workspace `.md` filename (for
    /// `Origin::Directory` and `Origin::Workspace`).
    pub prompt: Option<PathBuf>,
    /// Additional `.md` search directories for standalone `Origin::File` prompts.
    pub include_dirs: Vec<PathBuf>,
}

impl DescribeRequest {
    /// Selects a standalone `.md` prompt file on disk.
    #[must_use]
    pub fn file(path: impl Into<PathBuf>) -> Self {
        Self {
            origin: Origin::File,
            prompt: Some(path.into()),
            include_dirs: Vec::new(),
        }
    }

    /// Selects standalone inline Runvil Markdown text.
    #[must_use]
    pub fn source(markdown: impl Into<String>) -> Self {
        Self {
            origin: Origin::Source(markdown.into()),
            prompt: Some(PathBuf::from("inline.md")),
            include_dirs: Vec::new(),
        }
    }

    /// Selects an exact relative `.md` filename inside a workspace directory.
    #[must_use]
    pub fn workspace_dir(directory: impl Into<PathBuf>, prompt: impl Into<PathBuf>) -> Self {
        Self {
            origin: Origin::Directory(directory.into()),
            prompt: Some(prompt.into()),
            include_dirs: Vec::new(),
        }
    }

    /// Selects an exact relative `.md` filename inside an open [`Workspace`] snapshot.
    #[must_use]
    pub fn workspace(workspace: Workspace, prompt: impl Into<PathBuf>) -> Self {
        Self {
            origin: Origin::Workspace(workspace),
            prompt: Some(prompt.into()),
            include_dirs: Vec::new(),
        }
    }

    /// Adds standalone `.md` include search directories (`Origin::File` only).
    #[must_use]
    pub fn with_include_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.include_dirs = dirs;
        self
    }
}

/// Optional MCP tool behavior hints declared under `annotations:`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptAnnotations {
    /// Whether the prompt declares `readOnlyHint`.
    #[serde(rename = "readOnlyHint", skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    /// Whether the prompt declares `destructiveHint`.
    #[serde(rename = "destructiveHint", skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    /// Whether the prompt declares `idempotentHint`.
    #[serde(rename = "idempotentHint", skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    /// Whether the prompt declares `openWorldHint`.
    #[serde(rename = "openWorldHint", skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

/// One file and 1-based line coordinate where a model role is declared under `models:`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DescribedLocation {
    /// Finder lookup name of the prompt file declaring the role.
    pub file: String,
    /// 1-based line number of the role declaration, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<NonZeroU32>,
}

/// Identifies one capability a declared role needs after merging linked prompts.
///
/// # Examples
/// ```text
/// let signature = describe_prompt(DescribeRequest::file("grade.md"))?;
/// let reviewer = &signature.models["reviewer"];
/// assert!(reviewer.required_capabilities.contains(&DescribedCapability::Vision));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum DescribedCapability {
    /// Produces text.
    Text,
    /// Calls tools.
    Tools,
    /// Reads images.
    Vision,
    /// Produces images.
    Images,
}

/// Merged graph-wide contract for one declared [`ModelRole`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DescribedModelRole {
    /// Lists required capabilities in text, tools, vision, images order, including defaults.
    pub required_capabilities: Vec<DescribedCapability>,
    /// Whether this parameter expects an ordered array of models (`false` for scalar roles).
    pub multiple: bool,
    /// Inclusive minimum for lists, including the default of one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<u32>,
    /// Inclusive maximum for bounded lists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<u32>,
    /// Human-facing summary of this role's job, when declared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Largest `min_context` token minimum across the prompt graph, when declared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_context: Option<NonZeroU32>,
    /// Agreed `thinking` constraint across the prompt graph, when declared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<bool>,
    /// Agreed scalar `fallback` target role (or `"default"`), when declared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<ModelRole>,
    /// Declaration coordinates across the entry prompt and linked prompts.
    pub locations: Vec<DescribedLocation>,
}

/// Complete static signature of a parsed prompt graph, identical across CLI
/// `runvil describe`, `runvil daemon describe`, and MCP `runvil_describe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSignature {
    /// Entry prompt lookup filename (for example `"paperweight.md"` or `"inline.md"`).
    pub prompt: String,
    /// Entry prompt frontmatter `name` identifier.
    pub name: String,
    /// Optional human display title declared in frontmatter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Entry prompt frontmatter `description`.
    pub description: String,
    /// Optional per-prompt `models.loop` iteration limit (`1..=1000`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tool_iterations: Option<NonZeroU32>,
    /// Optional MCP behavior hints declared under `annotations:`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotations: Option<PromptAnnotations>,
    /// Entry prompt argument JSON Schema (`type: "object"`).
    pub args: Value,
    /// Merged `models` requirements across the entry prompt and all reachable linked prompts.
    pub models: BTreeMap<ModelRole, DescribedModelRole>,
    /// Sorted, deduplicated `<vendor>/<id>` Pack identifiers declared under `uses:` across the graph.
    pub packs: Vec<String>,
    /// Sorted lookup filenames of all transitively linked prompts (`prompts:`).
    pub linked_prompts: Vec<String>,
    /// Redacted discovery warnings (such as shadowed standalone include files), omitted when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Parses a prompt graph statically and extracts its [`PromptSignature`] with
/// zero credentials, zero Plugin loading, zero provider discovery, and zero
/// trial inputs.
///
/// # Errors
/// Returns [`HostFailure`] (`ExitKind::UsageOrCheck`) when the prompt or
/// workspace cannot be found, `runvil.toml` is invalid, any prompt in the graph
/// fails frontmatter/Markdown/Lua/version validation, or `models:` declarations
/// conflict across linked prompts.
pub fn describe_prompt(request: DescribeRequest) -> Result<PromptSignature, HostFailure> {
    let redactor = Redactor::from_env(None);
    let initial_display = request.prompt.as_deref().map_or_else(
        || String::from("<prompt>"),
        |p| p.to_string_lossy().into_owned(),
    );

    if !matches!(request.origin, Origin::File) && !request.include_dirs.is_empty() {
        return Err(parse_failure(
            Error::setup(
                "workspace",
                "include directories require a standalone prompt file",
            ),
            redactor,
            initial_display,
            true,
        ));
    }

    let mut discovery = match request.origin {
        Origin::Source(source) => {
            let name = String::from("inline.md");
            AgentPromptFinder::archived(name.clone(), BTreeMap::from([(name, source)])).map_err(
                |err| parse_failure(err, redactor.clone(), String::from("inline.md"), true),
            )?
        }
        Origin::File => {
            let Some(path) = request.prompt.as_deref() else {
                return Err(parse_failure(
                    Error::setup("workspace", "missing prompt file path"),
                    redactor,
                    initial_display,
                    true,
                ));
            };
            AgentPromptFinder::discover(path, &request.include_dirs).map_err(|err| {
                parse_failure(err, redactor.clone(), initial_display.clone(), true)
            })?
        }
        Origin::Directory(dir) => workspace::discover_static(&dir, request.prompt.as_deref())
            .map_err(|err| parse_failure(err, redactor.clone(), initial_display.clone(), true))?,
        Origin::Workspace(ws) => ws
            .discover_member(request.prompt.as_deref())
            .map_err(|err| parse_failure(err, redactor.clone(), initial_display.clone(), true))?,
    };

    let parsed = Prompt::parse(&*discovery.finder, &discovery.entry_name).map_err(|err| {
        HostFailure::new(
            enrich_parse_error(err, &discovery, &[], &[]),
            redactor.clone(),
            discovery.prompt_display.clone(),
            true,
        )
    })?;
    parsed.check_version().map_err(|err| {
        HostFailure::new(
            enrich_parse_error(err, &discovery, &[], &[]),
            redactor.clone(),
            discovery.prompt_display.clone(),
            true,
        )
    })?;

    for warning in &mut discovery.warnings {
        *warning = redactor.redact_str(warning).into_owned();
    }

    Ok(build_signature(
        &parsed,
        discovery.entry_name,
        discovery.warnings,
    ))
}

fn build_signature(parsed: &Prompt, entry_name: String, warnings: Vec<String>) -> PromptSignature {
    let fm = parsed.frontmatter();
    let info = parsed.tool_info();
    let annotations = (info.read_only_hint().is_some()
        || info.destructive_hint().is_some()
        || info.idempotent_hint().is_some()
        || info.open_world_hint().is_some())
    .then(|| PromptAnnotations {
        read_only_hint: info.read_only_hint(),
        destructive_hint: info.destructive_hint(),
        idempotent_hint: info.idempotent_hint(),
        open_world_hint: info.open_world_hint(),
    });

    let mut models = BTreeMap::new();
    for (role, req) in parsed.model_requirements() {
        let required_capabilities = req
            .capabilities()
            .map(|(ability, _)| match ability {
                ModelCapability::TextOutput => DescribedCapability::Text,
                ModelCapability::Tools => DescribedCapability::Tools,
                ModelCapability::ImageInput => DescribedCapability::Vision,
                ModelCapability::ImageOutput => DescribedCapability::Images,
            })
            .collect();
        let locations = req
            .locations()
            .iter()
            .map(|site| DescribedLocation {
                file: site.file().to_owned(),
                line: site.line(),
            })
            .collect();
        models.insert(
            role.clone(),
            DescribedModelRole {
                required_capabilities,
                multiple: req.multiple(),
                min: req.min(),
                max: req.max(),
                description: req.description().map(str::to_owned),
                min_context: req.min_context(),
                thinking: req.thinking(),
                fallback: req.fallback().cloned(),
                locations,
            },
        );
    }

    let mut pack_set = BTreeSet::new();
    for prompt in std::iter::once(parsed).chain(parsed.linked().map(std::sync::Arc::as_ref)) {
        for pack in prompt.frontmatter().uses() {
            pack_set.insert(format!("{}/{}", pack.vendor(), pack.id()));
        }
    }

    let mut linked_set = BTreeSet::new();
    for child in parsed.linked() {
        linked_set.insert(child.file().to_owned());
    }

    PromptSignature {
        prompt: entry_name,
        name: fm.name().to_owned(),
        title: fm.title().map(str::to_owned),
        description: fm.description().to_owned(),
        max_tool_iterations: fm.max_tool_iterations(),
        annotations,
        args: info.input_schema().clone(),
        models,
        packs: pack_set.into_iter().collect(),
        linked_prompts: linked_set.into_iter().collect(),
        warnings,
    }
}

impl Workspace {
    /// Statically inspects a workspace prompt's [`PromptSignature`] by exact
    /// relative `.md` filename without credentials or execution.
    ///
    /// # Errors
    /// Returns [`HostFailure`] if `name` is not in [`WorkspaceInfo::prompts`](super::WorkspaceInfo::prompts)
    /// or the prompt graph fails validation.
    pub fn describe(&self, name: impl AsRef<Path>) -> Result<PromptSignature, HostFailure> {
        describe_prompt(DescribeRequest::workspace(self.clone(), name.as_ref()))
    }
}
