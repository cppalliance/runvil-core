//! Cold-path Markdown help synthesis over the Engine language reference and
//! every installed Pack in a [`PluginSet`].

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::Arc;

use host_plugins::{PackCatalog, PluginSet};
use runvil_engine::markdown::write_shifted;
use runvil_engine::{engine_global_docs, engine_help};
use runvil_types::{Error, ErrorCode, ErrorFact, ToolDescriptor};
use serde_json::Value;

use crate::packs::{Installed, builtin_entries};

/// Synthetic Pack name and FQN representing the Engine language and built-in
/// Lua globals in help queries (`engine`, `runvil/engine`, `engine/<topic>`).
const ENGINE_PACK_ID: &str = "engine";
const ENGINE_PACK_FQN: &str = "runvil/engine";
const ENGINE_LANG_TOPIC: &str = "language";
const PRACTICES: &str = include_str!("../../../docs/practices.md");

/// A slice of documentation [`help`] and [`crate::Host::help`] render.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum HelpScope<'a> {
    /// Compact master index card listing valid scopes, installed Packs,
    /// tool IDs, and approximate byte sizes.
    Index,
    /// Complete manual: Engine reference, authoring guide and every installed Pack.
    All,
    /// Engine prompt language reference only.
    Engine,
    /// Authoring guide (`"practices"`), Engine topic (`"engine/tasks"`),
    /// installed Pack (`"web"` or `"runvil/web"`) or tool Lua id (`"web/fetch"`).
    Topic(&'a str),
}

impl<'a> From<&'a str> for HelpScope<'a> {
    /// Maps `"index"`, `"all"`, and `"engine"` to their built-in scopes and
    /// every other token to [`HelpScope::Topic`].
    fn from(raw: &'a str) -> Self {
        match raw {
            "index" => Self::Index,
            "all" => Self::All,
            "engine" => Self::Engine,
            topic => Self::Topic(topic),
        }
    }
}

/// Renders Markdown documentation for `scopes` over `packs` (plus the two
/// Harness built-in Packs and Engine reference) into one `String` before any
/// Host attachment. Passing `&[]` renders [`HelpScope::Index`].
///
/// # Errors
/// Returns [`ErrorCode::InvalidValue`] naming any unknown Pack or tool topic
/// and listing the valid scopes in this set.
pub fn help(packs: &PluginSet, scopes: &[HelpScope<'_>]) -> Result<String, Error> {
    // Scope validation, index estimates and rendering share one response
    // per query. The next request can see a different catalog.
    let mut entries: BTreeMap<Arc<str>, Installed> = packs
        .packs()
        .filter_map(|info| {
            let id = info.pack_id()?;
            Some((
                Arc::clone(&info.fqn),
                Installed {
                    id,
                    info: info.clone(),
                    is_builtin: false,
                },
            ))
        })
        .collect();
    for (id, info) in builtin_entries() {
        entries.insert(
            Arc::clone(&info.fqn),
            Installed {
                id,
                info,
                is_builtin: true,
            },
        );
    }
    let installed_entries: Vec<Installed> = entries.into_values().collect();
    let pages: Vec<_> = installed_entries
        .iter()
        .map(|installed| Page {
            packs,
            installed,
            catalog: OnceCell::new(),
            help: OnceCell::new(),
        })
        .collect();
    let effective = if scopes.is_empty() {
        &[HelpScope::Index][..]
    } else {
        scopes
    };

    // Resolve and validate every requested scope up front so deduplication is
    // order-independent (e.g. `[Engine, All]`, `[Topic("engine/var"), Engine]`,
    // or `[Topic("demo/echo"), Topic("demo")]` never duplicate overlapping
    // sections) and unknown topics fail cleanly.
    let mut wants_all = false;
    let mut wants_engine = false;
    let mut requested_packs: BTreeSet<&str> = BTreeSet::new();
    let mut resolved = Vec::with_capacity(effective.len());
    for &scope in effective {
        match scope {
            HelpScope::All => {
                wants_all = true;
                resolved.push(ResolvedScope::All);
            }
            HelpScope::Index => resolved.push(ResolvedScope::Index),
            HelpScope::Engine => {
                wants_engine = true;
                resolved.push(ResolvedScope::Engine);
            }
            HelpScope::Topic(topic) => {
                if topic == ENGINE_PACK_FQN {
                    wants_engine = true;
                    resolved.push(ResolvedScope::Engine);
                } else if let Some((name, body)) = find_engine_topic(topic) {
                    resolved.push(ResolvedScope::EngineTopic(name, body));
                } else if let Some(page) = find_pack(&pages, topic) {
                    requested_packs.insert(page.installed.info.fqn.as_ref());
                    resolved.push(ResolvedScope::Pack(page));
                } else if topic == "practices" {
                    resolved.push(ResolvedScope::Practices);
                } else if let Some((page, tool)) = find_tool(&pages, topic)? {
                    resolved.push(ResolvedScope::Tool(page, tool));
                } else {
                    return Err(unknown_topic_error(&pages, topic));
                }
            }
        }
    }

    let mut out = String::new();
    let mut emitted_all = false;
    let mut emitted_index = false;
    let mut emitted_practices = false;
    let mut emitted_engine = false;
    let mut emitted_engine_topics: BTreeSet<&'static str> = BTreeSet::new();
    let mut emitted_packs: BTreeSet<&str> = BTreeSet::new();
    let mut emitted_tools: BTreeSet<String> = BTreeSet::new();

    for item in resolved {
        match item {
            ResolvedScope::All => {
                if emitted_all {
                    continue;
                }
                emitted_all = true;
                push_section_break(&mut out);
                write_all(&pages, &mut out);
            }
            ResolvedScope::Index => {
                if emitted_index {
                    continue;
                }
                emitted_index = true;
                push_section_break(&mut out);
                write_index(&pages, &mut out);
            }
            ResolvedScope::Practices => {
                if !wants_all && !emitted_practices {
                    emitted_practices = true;
                    push_section_break(&mut out);
                    out.push_str(PRACTICES);
                }
            }
            ResolvedScope::Engine => {
                if wants_all || emitted_engine {
                    continue;
                }
                emitted_engine = true;
                push_section_break(&mut out);
                write_engine_pack(&mut out);
            }
            ResolvedScope::EngineTopic(name, body) => {
                if wants_all || wants_engine || !emitted_engine_topics.insert(name) {
                    continue;
                }
                push_section_break(&mut out);
                write_engine_topic(name, body, 1, &mut out);
            }
            ResolvedScope::Pack(page) => {
                if wants_all || !emitted_packs.insert(page.installed.info.fqn.as_ref()) {
                    continue;
                }
                push_section_break(&mut out);
                write_pack(page, 1, &mut out);
            }
            ResolvedScope::Tool(page, tool) => {
                let key = format!("{}/{}", page.installed.id, tool.info.name);
                if wants_all
                    || requested_packs.contains(page.installed.info.fqn.as_ref())
                    || !emitted_tools.insert(key)
                {
                    continue;
                }
                push_section_break(&mut out);
                write_tool(page, tool, 1, &mut out);
            }
        }
    }

    Ok(out)
}

/// A validated scope item ready for order-independent deduplication.
enum ResolvedScope<'a> {
    Index,
    All,
    Practices,
    Engine,
    EngineTopic(&'static str, &'static str),
    Pack(&'a Page<'a>),
    Tool(&'a Page<'a>, &'a Tool),
}

/// Inserts a Markdown horizontal rule separator when `out` already holds content.
fn push_section_break(out: &mut String) {
    if !out.is_empty() {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("\n---\n\n");
    }
}

/// Writes the compact master index card for all scopes in this set.
fn write_index(pages: &[Page<'_>], out: &mut String) {
    let engine_bytes = estimate_engine_bytes();
    let mut pack_summaries = Vec::new();
    let mut total_pack_bytes = 0usize;

    for page in pages {
        let approx = estimate_pack_bytes(page);
        total_pack_bytes += approx;
        pack_summaries.push((page, approx));
    }

    let approx_all = engine_bytes + total_pack_bytes + PRACTICES.len();

    let _ = writeln!(out, "# Runvil Help Index\n");
    let _ = writeln!(
        out,
        "Combine scopes in one request. Use `engine/<topic>` for Lua globals, a Pack name or `vendor/pack` for a whole Pack, and `pack/tool` for one tool.\n"
    );
    let _ = writeln!(out, "## Built-in Scopes\n");
    let _ = writeln!(
        out,
        "- `all` (~{}) - Complete manual including tool schemas and Pack documentation",
        format_bytes(approx_all)
    );
    let _ = writeln!(out, "- `index` - This compact scope directory");
    if find_pack(pages, "practices").is_none() {
        let _ = writeln!(
            out,
            "- `practices` (~{}) - Best practices for stages, state, model calls and replay",
            format_bytes(PRACTICES.len())
        );
    }
    let _ = writeln!(
        out,
        "- `{ENGINE_PACK_FQN}` (request `engine`, built-in - never declared in `uses:`, ~{}) - Prompt language syntax (~{}) and all {} built-in Lua globals",
        format_bytes(engine_bytes),
        format_bytes(engine_help().len()),
        engine_global_docs().len()
    );
    let mut engine_topics = Vec::with_capacity(1 + engine_global_docs().len());
    engine_topics.push(format!("`{ENGINE_PACK_ID}/{ENGINE_LANG_TOPIC}`"));
    for (name, _) in engine_global_docs() {
        engine_topics.push(format!("`{ENGINE_PACK_ID}/{name}`"));
    }
    let _ = writeln!(out, "  - Topics: {}\n", engine_topics.join(", "));
    let _ = writeln!(out, "## Installed Packs\n");

    for (page, approx) in pack_summaries {
        let installed = page.installed;
        let _ = write!(
            out,
            "- `{}` (`uses: [{}]`, ~{})",
            installed.info.fqn,
            declaration_name(installed),
            format_bytes(approx)
        );
        if !installed.info.description.is_empty() {
            let _ = write!(out, " - {}", installed.info.description);
        }
        let _ = writeln!(out);

        match page.tools() {
            Ok(tools) => {
                if !tools.is_empty() {
                    let ids: Vec<String> = tools
                        .iter()
                        .map(|tool| format!("`{}/{}`", installed.id, tool.info.name))
                        .collect();
                    let _ = writeln!(out, "  - Tools: {}", ids.join(", "));
                }
            }
            Err(err) => {
                let _ = writeln!(out, "  - Unavailable: {}", err.prose);
            }
        }
        if page.help().is_some() {
            let _ = writeln!(out, "  - Request `{}`", installed.id);
        }
    }
}

/// Writes the complete manual: synthetic `engine` Pack followed by every
/// installed Pack.
fn write_all(pages: &[Page<'_>], out: &mut String) {
    write_engine_pack(out);
    push_section_break(out);
    out.push_str(PRACTICES);
    out.push_str("\n---\n\n## Installed Packs\n\n");
    out.push_str(
        "Declare a Pack in frontmatter under `uses:` to require it and load its prelude.\n",
    );
    for page in pages {
        out.push('\n');
        write_pack(page, 3, out);
    }
}

/// Writes the full synthetic `engine` Pack (`engine/language` plus every
/// `engine/<global>` reference).
fn write_engine_pack(out: &mut String) {
    let _ = writeln!(
        out,
        "# `{ENGINE_PACK_FQN}` (built-in prompt language & Lua globals)\n"
    );
    write_engine_topic(ENGINE_LANG_TOPIC, engine_help(), 2, out);
    for &(name, body) in engine_global_docs() {
        out.push('\n');
        write_engine_topic(name, body, 2, out);
    }
}

/// Writes one `engine/<topic>` section starting at `heading_level` (1..=6).
fn write_engine_topic(name: &str, body: &str, heading_level: u8, out: &mut String) {
    write_hashes(heading_level, out);
    let _ = writeln!(out, " `{ENGINE_PACK_ID}/{name}`\n");
    write_shifted(body.trim_end(), heading_level, out);
    if !out.ends_with('\n') {
        out.push('\n');
    }
}

/// A bare name in prompt frontmatter resolves under the runvil vendor.
fn declaration_name(installed: &Installed) -> &str {
    let fqn = installed.info.fqn.as_ref();
    fqn.strip_prefix("runvil/").unwrap_or(fqn)
}

/// Writes one Pack section starting at heading level `base_level` (1..=6).
fn write_pack(page: &Page<'_>, base_level: u8, out: &mut String) {
    let installed = page.installed;
    write_hashes(base_level, out);
    let _ = writeln!(
        out,
        " `{}` (`uses: [{}]`)\n",
        installed.info.fqn,
        declaration_name(installed)
    );
    if !installed.info.description.is_empty() {
        let _ = writeln!(out, "{}\n", installed.info.description);
    }

    let sub_level = base_level.saturating_add(1).min(6);
    let tool_level = base_level.saturating_add(2).min(6);

    match page.tools() {
        Ok(tools) if !tools.is_empty() => {
            write_hashes(sub_level, out);
            let _ = writeln!(out, " Tools\n");
            for tool in tools {
                write_tool(page, tool, tool_level, out);
            }
        }
        Ok(_) => {}
        Err(err) => {
            let _ = writeln!(out, "Unavailable: {}\n", err.prose);
        }
    }

    if let Some(help) = page.help() {
        write_hashes(sub_level, out);
        let _ = writeln!(out, " Pack documentation\n");
        write_shifted(help.trim_end(), sub_level, out);
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
    }
}

/// Writes one tool's full documentation (Lua id, wire name, flags, description,
/// complete input/output JSON schemas, and any `tool_help` authoring notes).
fn write_tool(page: &Page<'_>, entry: &Tool, heading_level: u8, out: &mut String) {
    let tool = &entry.info;
    let lua_id = format!("{}/{}", page.installed.id, tool.name);
    let wire_name = tool.effective_wire_name();
    write_hashes(heading_level, out);
    if wire_name == lua_id {
        let _ = writeln!(out, " `{lua_id}`\n");
    } else {
        let _ = writeln!(out, " `{lua_id}` (wire name: `{wire_name}`)\n");
    }

    let flags = tool_flags(tool);
    if !flags.is_empty() {
        let _ = writeln!(out, "- Flags: {}", flags.join(", "));
    }
    if tool.model_only_call {
        let _ = writeln!(out, "- Offer to the model: `tools.offer(\"{lua_id}\")`\n");
    } else {
        let _ = writeln!(out, "- Lua call: `tools.call(\"{lua_id}\", {{ ... }})`\n");
    }
    let _ = writeln!(out, "{}\n", tool.description.trim_end());

    let _ = writeln!(out, "Input schema:\n");
    let _ = writeln!(out, "```json");
    if let Ok(pretty) = serde_json::to_string_pretty(&tool.input_schema) {
        out.push_str(&pretty);
    } else {
        out.push_str(&tool.input_schema.to_string());
    }
    let _ = writeln!(out, "\n```\n");

    if let Some(output_schema) = &tool.output_schema {
        let _ = writeln!(out, "Output schema:\n");
        let _ = writeln!(out, "```json");
        if let Ok(pretty) = serde_json::to_string_pretty(output_schema) {
            out.push_str(&pretty);
        } else {
            out.push_str(&output_schema.to_string());
        }
        let _ = writeln!(out, "\n```\n");
    }

    if let Some(notes) = page.notes(entry) {
        let _ = writeln!(out, "Authoring notes:\n");
        write_shifted(notes.trim_end(), heading_level, out);
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
    }
}

/// Collects compact human-readable flag and hint labels for `tool`.
fn tool_flags(tool: &ToolDescriptor) -> Vec<&'static str> {
    let mut flags = Vec::new();
    if tool.read_only_hint == Some(true) {
        flags.push("read-only");
    }
    if tool.destructive_hint == Some(true) {
        flags.push("destructive");
    }
    if tool.idempotent_hint == Some(true) {
        flags.push("idempotent");
    }
    if tool.open_world_hint == Some(true) {
        flags.push("open-world");
    }
    if tool.changes_files {
        flags.push("changes-files");
    }
    if tool.structured_output {
        flags.push("structured-output");
    }
    if tool.survives_stop {
        flags.push("survives-stop");
    }
    if tool.observe_replay {
        flags.push("observe-replay");
    }
    if tool.describes_tools {
        flags.push("describes-tools");
    }
    if tool.model_only_call {
        flags.push("model-only");
    }
    flags
}

/// Finds a synthetic `engine/<topic>` documentation page.
fn find_engine_topic(topic: &str) -> Option<(&'static str, &'static str)> {
    let name = topic.strip_prefix("engine/")?;
    if name == ENGINE_LANG_TOPIC {
        return Some((ENGINE_LANG_TOPIC, engine_help()));
    }
    engine_global_docs()
        .iter()
        .copied()
        .find(|&(global, _)| global == name)
}

/// Estimates the rendered byte length of the synthetic `engine` section.
fn estimate_engine_bytes() -> usize {
    let mut bytes = engine_help().len() + 96;
    for &(name, body) in engine_global_docs() {
        bytes += name.len() + body.len() + 24;
    }
    bytes
}

/// Finds an installed Pack by exact FQN (`"runvil/web"`) or Pack id (`"web"`).
fn find_pack<'a>(pages: &'a [Page<'a>], topic: &str) -> Option<&'a Page<'a>> {
    pages.iter().find(|page| {
        let fqn = page.installed.info.fqn.as_ref();
        fqn == topic || fqn.split_once('/').is_some_and(|(_, id)| id == topic)
    })
}

/// Finds a tool by its Lua id (`"<pack_id>/<tool_name>"`).
///
/// # Errors
/// Returns an [`Error`] naming the Pack's unavailability reason when the Pack
/// exists in this set but cannot supply its tool list.
fn find_tool<'a>(
    pages: &'a [Page<'a>],
    topic: &str,
) -> Result<Option<(&'a Page<'a>, &'a Tool)>, Error> {
    let Some((pack_id, tool_name)) = topic.split_once('/') else {
        return Ok(None);
    };
    let Some(page) = find_pack(pages, pack_id) else {
        return Ok(None);
    };
    let tools = match page.tools() {
        Ok(tools) => tools,
        Err(cause) => {
            let prose = format!(
                "cannot inspect tool `{topic}` because Pack `{}` is unavailable: {}",
                page.installed.info.fqn, cause.prose
            );
            let mut error = Error::new(cause.code, prose.clone(), prose).with_cause(cause);
            error.facts.insert(ErrorFact::Name, Value::from(topic));
            return Err(error);
        }
    };
    Ok(tools
        .iter()
        .find(|tool| tool.info.name == tool_name)
        .map(|tool| (page, tool)))
}

struct Page<'a> {
    packs: &'a PluginSet,
    installed: &'a Installed,
    catalog: OnceCell<Result<Catalog, Error>>,
    help: OnceCell<Option<String>>,
}

struct Catalog {
    tools: Vec<Tool>,
    notes: Option<String>,
}

struct Tool {
    info: ToolDescriptor,
    notes: OnceCell<Option<String>>,
}

impl Page<'_> {
    fn catalog(&self) -> &Result<Catalog, Error> {
        let installed = self.installed;
        self.catalog.get_or_init(|| {
            if installed.is_builtin {
                return Ok(Catalog {
                    tools: Vec::new(),
                    notes: None,
                });
            }
            let PackCatalog { tools, notes } =
                self.packs.pack_catalog(installed.info.fqn.as_ref())?;
            let tools = tools
                .into_iter()
                .map(|info| Tool {
                    info,
                    notes: OnceCell::new(),
                })
                .collect();
            Ok(Catalog { tools, notes })
        })
    }

    fn tools(&self) -> Result<&[Tool], &Error> {
        self.catalog()
            .as_ref()
            .map(|catalog| catalog.tools.as_slice())
    }

    fn help(&self) -> Option<&str> {
        if let Some(text) = self
            .installed
            .info
            .help
            .as_deref()
            .filter(|s| !s.is_empty())
        {
            return Some(text);
        }
        if let Ok(catalog) = self.catalog()
            && let Some(text) = &catalog.notes
            && !text.is_empty()
        {
            return Some(text);
        }
        if self.installed.is_builtin {
            return None;
        }
        let fqn = self.installed.info.fqn.as_ref();
        self.help
            .get_or_init(|| match self.packs.pack_help(fqn) {
                Ok(notes) => notes,
                Err(error) => {
                    tracing::debug!(pack = fqn, %error, "Pack help query failed");
                    None
                }
            })
            .as_deref()
    }

    fn notes<'a>(&self, tool: &'a Tool) -> Option<&'a str> {
        if self.installed.is_builtin {
            return None;
        }
        let fqn = self.installed.info.fqn.as_ref();
        tool.notes
            .get_or_init(|| match self.packs.tool_help(fqn, &tool.info.name) {
                Ok(notes) => notes,
                Err(error) => {
                    tracing::debug!(
                        pack = fqn,
                        tool = %tool.info.name,
                        %error,
                        "tool help query failed"
                    );
                    None
                }
            })
            .as_deref()
    }
}

/// Estimates the rendered byte length of one Pack section for the index card.
fn estimate_pack_bytes(page: &Page<'_>) -> usize {
    let installed = page.installed;
    let mut bytes = installed.info.fqn.len() + installed.info.description.len() + 32;
    if let Some(text) = page.help() {
        bytes += text.len() + 24;
    }
    if let Ok(tools) = page.tools() {
        for entry in tools {
            let tool = &entry.info;
            bytes +=
                tool.name.len() + tool.description.len() + tool.input_schema.to_string().len() + 96;
            if let Some(schema) = &tool.output_schema {
                bytes += schema.to_string().len() + 32;
            }
            if let Some(notes) = page.notes(entry) {
                bytes += notes.len() + 24;
            }
        }
    }
    bytes
}

/// Formats a byte count cleanly for the master index card.
fn format_bytes(bytes: usize) -> String {
    if bytes >= 1024 {
        let kb_tenths = (bytes * 10 + 512) / 1024;
        if kb_tenths.is_multiple_of(10) {
            format!("{} KB", kb_tenths / 10)
        } else {
            format!("{}.{} KB", kb_tenths / 10, kb_tenths % 10)
        }
    } else {
        format!("{bytes} B")
    }
}

/// Writes `level` ASCII `#` characters (clamped to 1..=6) into `out`.
fn write_hashes(level: u8, out: &mut String) {
    for _ in 0..level.clamp(1, 6) {
        out.push('#');
    }
}

/// Builds a model-readable `InvalidValue` error naming the unknown help topic
/// and listing every valid scope in this set.
fn unknown_topic_error(pages: &[Page<'_>], topic: &str) -> Error {
    let mut valid = vec!["index".to_owned(), "all".to_owned(), "engine".to_owned()];
    if find_pack(pages, "practices").is_none() {
        valid.push("practices".to_owned());
    }
    for page in pages {
        valid.push(page.installed.id.to_string());
    }
    let (prefix, name) = topic.split_once('/').unwrap_or((topic, topic));
    let suggestion = if let Some(page) = find_pack(pages, name) {
        format!("Request the Pack as `{}`.", page.installed.id)
    } else if let Some((global, _)) = find_engine_topic(&format!("engine/{prefix}")) {
        format!("Request `engine/{global}` for this Lua API.")
    } else {
        String::from("Use `engine/<topic>`, `vendor/pack` or `pack/tool`.")
    };
    let message = format!("unknown help scope `{topic}`");
    let prose = format!(
        "{suggestion} Valid alternatives to `{topic}` include {}.",
        valid.join(", ")
    );
    let mut error = Error::new(ErrorCode::InvalidValue, message, prose);
    error.facts.insert(ErrorFact::Name, Value::from(topic));
    error
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use runvil_engine::{engine_global_docs, engine_help};
    use runvil_plugin_sdk as sdk;
    use runvil_plugin_sys::RV_MAX_HELP;
    use runvil_types::ErrorCode;
    use serde_json::json;

    use super::{HelpScope, help};
    use crate::{Host, PluginSet, PromptSet};

    thread_local! {static CREATED: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};}
    struct Demo<const NOTES: bool>;
    impl<const NOTES: bool> sdk::Plugin for Demo<NOTES> {
        const NAME: &'static str = "demo";
        const VERSION: &'static str = "1";
        const PACKS: &'static [sdk::PackInfo] = &[sdk::PackInfo::new("acme/demo")
            .description("Demo tools and prelude")
            .help(if NOTES {
                "# Demo Prelude\n\n```lua\n# comment inside fence\ndemo.run()\n```\n"
            } else {
                ""
            })];
        fn load(_: &str) -> Result<Self, sdk::Refusal> {
            Ok(Self)
        }
        fn new_pack(&self, _: &str, _: &str) -> Result<Box<dyn sdk::Pack>, sdk::Refusal> {
            CREATED.set(CREATED.get() + 1);
            Err(sdk::Refusal::new("execution unavailable"))
        }
        fn tool_help(&self, _: &str, tool: &str) -> &'static str {
            if tool == "echo" {
                "Returns the exact input string."
            } else {
                ""
            }
        }
        fn tools(&self, _: &str) -> Vec<sdk::ToolInfo> {
            vec![
                sdk::ToolInfo::new(
                    "echo",
                    "Echo text back.",
                    json!({
                        "type": "object",
                        "properties": { "text": { "type": "string" } },
                        "required": ["text"]
                    }),
                )
                .with_wire_name("Echo")
                .with_read_only_hint(Some(true)),
                sdk::ToolInfo::new("ask", "Ask a question.", json!({})).with_model_only_call(true),
            ]
        }
    }

    fn host_with_demo() -> Arc<PluginSet> {
        PluginSet::builder()
            .with_plugin(sdk::entry::<Demo<true>>)
            .build()
            .0
    }

    #[test]
    fn examples_offer_model_only_tools_and_call_ordinary_tools() {
        let text = help(&host_with_demo(), &["demo".into()]).unwrap();
        assert!(text.contains(r#"tools.offer("demo/ask")"#));
        assert!(!text.contains(r#"tools.call("demo/ask""#));
        assert!(text.contains(r#"tools.call("demo/echo", { ... })"#));
    }

    #[test]
    fn cold_tool_notes_are_available_with_or_without_pack_notes() {
        CREATED.set(0);
        let (plain, _) = PluginSet::builder()
            .with_plugin(sdk::entry::<Demo<false>>)
            .build();
        for (set, notes) in [(plain, false), (host_with_demo(), true)] {
            let text = help(&set, &[HelpScope::from("demo")]).unwrap();
            assert_eq!(text.contains("Demo Prelude"), notes);
            assert!(text.contains("Returns the exact input string."));
        }
        assert_eq!(CREATED.get(), 0);
    }

    #[test]
    fn empty_scopes_returns_master_index_with_engine_topics_pack_and_tools() {
        let set = host_with_demo();
        let index = help(&set, &[]).expect("index renders");
        assert!(index.contains("# Runvil Help Index"));
        assert!(index.contains("`runvil/engine` (request `engine`"));
        assert!(index.contains("`engine/language`"));
        assert!(index.contains("`engine/tools`"));
        assert!(index.contains("`engine/var`"));
        assert!(index.contains("`acme/demo` (`uses: [acme/demo]`"));
        assert!(index.contains("`demo/echo`"));
        assert!(index.contains("Request `demo`"));
    }

    #[test]
    fn model_topic_explains_selection_inspection_and_recovery_on_its_own() {
        let set = host_with_demo();
        let topic = HelpScope::from("engine/models");
        assert!(help(&set, &[]).unwrap().contains("`engine/models`"));
        let text = help(&set, &[topic]).unwrap();
        assert!(text.starts_with("# `engine/models`\n\n## `models`\n"));
        assert_eq!(help(&set, &[topic, topic]).unwrap(), text);
        for example in [
            "models.get(role_or_handle [, options])",
            "models.use(role_or_handle [, options])",
            "effort = \"highest\"",
            "\"max\"",
            "thinking_budget = 4096",
            "thinking = \"default\"",
            "effort_levels",
            "default_effort",
            "thinking_mode",
            "budget_range",
            "context_kind",
            "max_output",
            "pcall(models.get",
            "type(err) == \"table\" and err.reason == \"unsupported_setting\" and err.name == \"effort\"",
            "error(err)",
            "unknown_capability",
            "conflicting_settings",
            "requirement_conflict",
        ] {
            assert!(text.contains(example), "engine/models lacks {example}");
        }
    }

    #[test]
    fn model_examples_render_once_beside_model_independent_pack_help() {
        let set = host_with_demo();
        let topic = HelpScope::from("engine/models");
        let tool = HelpScope::from("demo/echo");
        let example = "pcall(models.get";
        let notes = help(&set, &[tool]).unwrap();
        assert!(!notes.contains(example));
        let combined = help(&set, &[tool, topic, HelpScope::All]).unwrap();
        assert_eq!(combined, help(&set, &[HelpScope::All]).unwrap());
        for text in [combined, help(&set, &[HelpScope::Engine, topic]).unwrap()] {
            assert_eq!(text.matches("## `engine/models`\n").count(), 1);
            assert_eq!(text.matches(example).count(), 1);
        }
    }

    #[test]
    fn individual_engine_help_pages_fit_the_help_limit() {
        let set = host_with_demo();
        for topic in engine_global_docs()
            .iter()
            .map(|(name, _)| format!("engine/{name}"))
            .chain(["engine/language".to_owned(), "practices".to_owned()])
        {
            let text = help(&set, &[HelpScope::Topic(&topic)]).unwrap();
            assert!(text.len() <= RV_MAX_HELP, "{topic}: {} bytes", text.len());
        }
    }

    #[test]
    fn all_includes_engine_globals_full_schema_tool_notes_and_shifted_prelude() {
        let set = host_with_demo();
        let full = help(&set, &[HelpScope::All]).expect("all renders");
        assert!(full.contains("# `runvil/engine` (built-in prompt language & Lua globals)"));
        assert!(full.contains("## `engine/language`"));
        assert!(full.contains("### Runvil Prompt Language Reference"));
        assert!(full.contains("## `engine/tools`"));
        assert!(full.contains("tools.offer"));
        assert!(full.contains("### `acme/demo` (`uses: [acme/demo]`)"));
        assert!(full.contains("`demo/echo` (wire name: `Echo`)"));
        assert!(full.contains("\"required\": [\n    \"text\"\n  ]"));
        assert!(full.contains("Returns the exact input string."));
        assert!(full.contains("#### Pack documentation"));
        // `# Demo Prelude` shifts under the Pack documentation heading,
        // while `# comment inside fence` stays untouched.
        assert!(full.contains("##### Demo Prelude"));
        assert!(full.contains("# comment inside fence"));
    }

    #[test]
    fn subset_queries_support_engine_topics_pack_id_fqn_tool_id_and_multi_scope_batching() {
        let set = host_with_demo();
        let engine_full = help(&set, &[HelpScope::Engine]).expect("engine scope");
        let engine_fqn = help(&set, &[HelpScope::from("runvil/engine")]).expect("engine by fqn");
        assert_eq!(engine_full, engine_fqn);
        assert!(engine_full.contains("## `engine/language`"));
        for &(global, _) in engine_global_docs() {
            assert!(
                engine_full.contains(&format!("## `engine/{global}`")),
                "missing engine/{global}"
            );
        }

        let lang_only = help(&set, &[HelpScope::from("engine/language")]).expect("engine/language");
        assert!(lang_only.starts_with("# `engine/language`"));
        assert!(lang_only.contains("## Runvil Prompt Language Reference"));
        assert!(!lang_only.contains("## `engine/tools`"));
        assert!(!engine_help().is_empty());

        let engine_tools = help(&set, &[HelpScope::from("engine/tools")]).expect("engine/tools");
        assert!(engine_tools.starts_with("# `engine/tools`"));
        assert!(engine_tools.contains("tools.offer"));
        assert!(!engine_tools.contains("```json\n{\n  \"properties\""));

        let pack_by_id = help(&set, &[HelpScope::from("demo")]).expect("pack by id");
        let pack_by_fqn = help(&set, &[HelpScope::from("acme/demo")]).expect("pack by fqn");
        assert_eq!(pack_by_id, pack_by_fqn);
        assert!(pack_by_id.starts_with("# `acme/demo` (`uses: [acme/demo]`)"));
        assert!(pack_by_id.contains("### Demo Prelude"));

        let echo_only = help(&set, &[HelpScope::from("demo/echo")]).expect("tool by lua id");
        assert!(echo_only.starts_with("# `demo/echo` (wire name: `Echo`)"));
        assert!(echo_only.contains("Returns the exact input string."));
        assert!(!echo_only.contains("Demo Prelude"));

        let combined = help(
            &set,
            &[
                HelpScope::Engine,
                HelpScope::from("demo"),
                HelpScope::Engine,
            ],
        )
        .expect("batched scopes");
        assert_eq!(
            combined
                .matches("### Runvil Prompt Language Reference")
                .count(),
            1,
            "duplicate scopes are deduplicated"
        );
        assert!(combined.contains("# `acme/demo` (`uses: [acme/demo]`)"));
    }

    #[test]
    fn unknown_scope_returns_invalid_value_listing_valid_scopes() {
        let set = host_with_demo();
        for bad in ["nonexistent", "engine/nonexistent"] {
            let err = help(&set, &[HelpScope::from(bad)]).expect_err("unknown scope fails");
            assert_eq!(err.code, ErrorCode::InvalidValue);
            assert!(err.prose.contains(bad));
            assert!(err.prose.contains("engine"));
            assert!(err.prose.contains("demo"));
        }
    }

    #[test]
    fn misplaced_pack_and_global_names_suggest_their_actual_scopes() {
        let set = host_with_demo();
        for (bad, scope) in [
            ("other/demo", "`demo`"),
            ("models", "`engine/models`"),
            ("tasks/fanout", "`engine/tasks`"),
        ] {
            let err = help(&set, &[HelpScope::from(bad)]).unwrap_err();
            assert!(err.prose.contains(scope), "{}", err.prose);
        }
    }

    #[test]
    fn practices_is_listed_and_only_appears_once_in_combined_help() {
        let set = host_with_demo();
        assert!(help(&set, &[]).unwrap().contains("`practices`"));
        let guide = HelpScope::from("practices");
        let text = help(&set, &[guide, guide]).unwrap();
        assert!(text.starts_with("# Best practices"));
        for scopes in [[guide, HelpScope::All], [HelpScope::All, guide]] {
            assert_eq!(help(&set, &scopes).unwrap().matches(&text).count(), 1);
        }
    }

    #[test]
    fn overlapping_scopes_deduplicate_regardless_of_order() {
        let set = host_with_demo();
        let engine_then_all =
            help(&set, &[HelpScope::Engine, HelpScope::All]).expect("engine then all");
        assert_eq!(
            engine_then_all
                .matches("### Runvil Prompt Language Reference")
                .count(),
            1
        );
        assert_eq!(
            engine_then_all
                .matches("`acme/demo` (`uses: [acme/demo]`)")
                .count(),
            1
        );

        let global_then_engine = help(&set, &[HelpScope::from("engine/var"), HelpScope::Engine])
            .expect("global then engine");
        assert_eq!(global_then_engine.matches("## `engine/var`").count(), 1);
        assert!(!global_then_engine.starts_with("# `engine/var`"));

        let duplicate_globals = help(
            &set,
            &[HelpScope::from("engine/var"), HelpScope::from("engine/var")],
        )
        .expect("duplicate globals");
        assert_eq!(duplicate_globals.matches("# `engine/var`").count(), 1);

        let tool_then_pack = help(
            &set,
            &[HelpScope::from("demo/echo"), HelpScope::from("demo")],
        )
        .expect("tool then pack");
        assert_eq!(
            tool_then_pack
                .matches("`demo/echo` (wire name: `Echo`)")
                .count(),
            1
        );
    }

    #[test]
    fn tool_topic_on_unavailable_pack_propagates_unavailability_reason() {
        struct Down;
        impl sdk::Plugin for Down {
            const NAME: &'static str = "down";
            const VERSION: &'static str = "1";
            const PACKS: &'static [sdk::PackInfo] = &[sdk::PackInfo::new("acme/down")];
            fn load(_: &str) -> Result<Self, sdk::Refusal> {
                Ok(Self)
            }
            fn tools(&self, _: &str) -> Vec<sdk::ToolInfo> {
                vec![sdk::ToolInfo::new(
                    "invalid name",
                    "Invalid tool.",
                    json!({}),
                )]
            }
        }
        let host = Host::builder(Arc::new(PromptSet::new()))
            .with_plugin(sdk::entry::<Down>)
            .build();
        let err = host
            .help(&[HelpScope::from("down/ping")])
            .expect_err("unavailable pack tool fails");
        assert_eq!(err.code, ErrorCode::ToolOther);
        assert!(err.prose.contains("unavailable"));
        assert!(err.prose.contains("acme/down"));
    }
}
