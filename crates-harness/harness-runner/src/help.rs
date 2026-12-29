//! Cold-path Markdown help synthesis over the Engine language reference and
//! every installed Pack in a [`PluginSet`].

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::Arc;

use host_plugins::{PackCatalog, PluginSet};
use runvil_engine::markdown::write_shifted;
pub use runvil_help_pages::HelpPages;
use runvil_help_pages::Page as Article;
use runvil_types::{Error, ErrorCode, ErrorFact, ToolDescriptor};
use serde_json::Value;

use crate::packs::{Installed, builtin_entries};

const ENGINE_PACK_FQN: &str = "runvil/engine";

/// A slice of documentation [`help`] and [`crate::Host::help`] render.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum HelpScope<'a> {
    /// Compact directory of topics and approximate byte sizes.
    Index,
    /// Complete manual: Engine reference, authoring guide and every installed Pack.
    All,
    /// Engine prompt language reference only.
    Engine,
    /// Authoring guide (`"guide/practices"`), Engine topic (`"reference/tasks"`),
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
/// Returns [`ErrorCode::InvalidValue`] naming an unknown topic, or the
/// catalog error for a tool in an unavailable Pack.
pub fn help(packs: &PluginSet, scopes: &[HelpScope<'_>]) -> Result<String, Error> {
    render(packs, scopes, runvil_help_pages::embedded(), false)
}

/// Renders the same scopes as [`help()`] using a validated snapshot for
/// authored text. The installed Packs still determine available tools and schemas.
///
/// # Errors
/// Returns the same lookup errors as [`help()`], or a setup error
/// if the snapshot lacks an installed first-party Plugin's Pack overview.
pub fn help_with_pages(
    packs: &PluginSet,
    scopes: &[HelpScope<'_>],
    pages: &HelpPages,
) -> Result<String, Error> {
    render(packs, scopes, pages, true)
}

fn render(
    packs: &PluginSet,
    scopes: &[HelpScope<'_>],
    articles: &HelpPages,
    live: bool,
) -> Result<String, Error> {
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
        .map(|installed| {
            let source = if live && first_party(installed) {
                let key = format!("plugins/{}", installed.id);
                let overview = articles.get(&key).ok_or_else(|| missing_page(&key))?;
                Some((articles, overview))
            } else {
                None
            };
            Ok(Page {
                packs,
                installed,
                source,
                catalog: OnceCell::new(),
                help: OnceCell::new(),
            })
        })
        .collect::<Result<_, Error>>()?;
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
                if let Some(page) = find_pack(&pages, topic) {
                    requested_packs.insert(page.installed.info.fqn.as_ref());
                    resolved.push(ResolvedScope::Pack(page));
                } else if let Some((page, tool)) = find_tool(&pages, topic)? {
                    resolved.push(ResolvedScope::Tool(page, tool));
                } else if topic == ENGINE_PACK_FQN {
                    wants_engine = true;
                    resolved.push(ResolvedScope::Engine);
                } else if let Some((key, article)) = find_article(articles, topic) {
                    resolved.push(ResolvedScope::Article(key, article));
                } else {
                    return Err(unknown_topic_error(articles, &pages, topic));
                }
            }
        }
    }

    let mut out = String::new();
    let mut emitted_all = false;
    let mut emitted_index = false;
    let mut emitted_engine = false;
    let mut emitted_articles = BTreeSet::new();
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
                write_all(articles, &pages, &mut out);
            }
            ResolvedScope::Index => {
                if emitted_index {
                    continue;
                }
                emitted_index = true;
                push_section_break(&mut out);
                write_index(articles, &pages, &mut out)?;
            }
            ResolvedScope::Engine => {
                if wants_all || emitted_engine {
                    continue;
                }
                emitted_engine = true;
                push_section_break(&mut out);
                write_engine_pack(articles, &mut out);
            }
            ResolvedScope::Article(key, article) => {
                if wants_all || (wants_engine && engine_topic(key)) || !emitted_articles.insert(key)
                {
                    continue;
                }
                push_section_break(&mut out);
                out.push_str(&article.body);
                if key == "plugins" {
                    write_cards(&pages, &mut out);
                } else {
                    write_navigation(articles, key, &mut out);
                }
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
    Engine,
    Article(&'a str, &'a Article),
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

fn write_index(articles: &HelpPages, pages: &[Page<'_>], out: &mut String) -> Result<(), Error> {
    let index = articles.get("index").ok_or_else(|| missing_page("index"))?;
    out.push_str(&index.body);
    write_navigation(articles, "", out);
    let mut engine_bytes = 0;
    let mut all_bytes: usize = pages.iter().map(estimate_pack_bytes).sum();
    for (key, article) in host_articles(articles) {
        all_bytes += article.body.len();
        if engine_topic(key) {
            engine_bytes += article.body.len() + key.len() + 24;
        }
    }
    let _ = writeln!(
        out,
        "- `engine` (~{}) - Prompt language and Lua globals",
        format_bytes(engine_bytes)
    );
    let _ = writeln!(
        out,
        "- `all` (~{}) - Complete manual including Pack documentation and tool schemas",
        format_bytes(all_bytes)
    );
    Ok(())
}

fn write_navigation(articles: &HelpPages, parent: &str, out: &mut String) {
    let mut first = true;
    for (key, article) in host_articles(articles) {
        if key.rsplit_once('/').map_or("", |(dir, _)| dir) == parent {
            if first {
                out.push('\n');
                first = false;
            }
            let _ = writeln!(
                out,
                "- `{key}` (~{}) - {}",
                format_bytes(article.body.len()),
                article.summary
            );
        }
    }
}

fn write_cards(pages: &[Page<'_>], out: &mut String) {
    out.push('\n');
    for page in pages {
        let installed = page.installed;
        let _ = write!(
            out,
            "- `{}` (`uses: [{}]`, ~{})",
            installed.info.fqn,
            declaration_name(installed),
            format_bytes(estimate_pack_bytes(page))
        );
        if !page.description().is_empty() {
            let _ = write!(out, " - {}", page.description());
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
        let _ = writeln!(out, "  - Request `{}`", installed.id);
    }
}

/// Writes the complete manual: synthetic `engine` Pack followed by every
/// installed Pack.
fn write_all(articles: &HelpPages, pages: &[Page<'_>], out: &mut String) {
    write_engine_pack(articles, out);
    for (key, article) in host_articles(articles) {
        if !engine_topic(key) {
            push_section_break(out);
            out.push_str(&article.body);
        }
    }
    for page in pages {
        out.push('\n');
        write_pack(page, 3, out);
    }
}

fn write_engine_pack(articles: &HelpPages, out: &mut String) {
    let _ = writeln!(
        out,
        "# `{ENGINE_PACK_FQN}` (built-in prompt language & Lua globals)\n"
    );
    for (key, article) in host_articles(articles) {
        if engine_topic(key) {
            let _ = writeln!(out, "## `{key}`\n");
            write_shifted(article.body.trim_end(), 2, out);
            out.push('\n');
        }
    }
}

fn first_party(installed: &Installed) -> bool {
    !installed.is_builtin && installed.info.fqn.starts_with("runvil/")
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
    if !first_party(installed) && !installed.info.description.is_empty() {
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

fn engine_topic(key: &str) -> bool {
    matches!(key.split('/').next(), Some("manual" | "reference"))
}

// Pack articles are reachable only through installed Packs and their catalogs.
fn host_articles(articles: &HelpPages) -> impl Iterator<Item = (&str, &Article)> {
    articles.iter().filter(|(key, _)| {
        engine_topic(key) || matches!(*key, "guide" | "plugins") || key.starts_with("guide/")
    })
}

fn find_article<'a>(articles: &'a HelpPages, topic: &str) -> Option<(&'a str, &'a Article)> {
    let alias;
    let key = match topic {
        "engine/language" => "manual",
        "practices" => "guide/practices",
        _ => {
            if let Some(global) = topic.strip_prefix("engine/") {
                alias = format!("reference/{global}");
                &alias
            } else {
                topic
            }
        }
    };
    host_articles(articles).find(|&(candidate, _)| candidate == key)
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
    source: Option<(&'a HelpPages, &'a Article)>,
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
    fn description(&self) -> &str {
        self.source
            .map_or(self.installed.info.description.as_ref(), |(_, overview)| {
                overview.summary.as_str()
            })
    }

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
        if let Some((_, overview)) = self.source {
            return Some(&overview.body);
        }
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

    fn notes<'a>(&'a self, tool: &'a Tool) -> Option<&'a str> {
        if let Some((articles, _)) = self.source {
            let key = format!("plugins/{}/tools/{}", self.installed.id, tool.info.name);
            return articles.get(&key).map(|article| article.body.as_str());
        }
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
    let mut bytes = installed.info.fqn.len() + page.description().len() + 32;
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

fn missing_page(key: &str) -> Error {
    let mut error = Error::setup(
        "help_page",
        format!("Missing help topic `{key}`. Restore the required page in the candidate tree."),
    );
    error.facts.insert(ErrorFact::Path, Value::from(key));
    error
}

fn unknown_topic_error(articles: &HelpPages, pages: &[Page<'_>], topic: &str) -> Error {
    let (prefix, name) = topic.split_once('/').unwrap_or((topic, topic));
    let global = format!("reference/{prefix}");
    let tool_topic;
    let suggestion = if let Some(page) = find_pack(pages, prefix) {
        if let Some(tool) = page
            .tools()
            .ok()
            .and_then(|tools| tools.iter().find(|tool| one_edit(name, &tool.info.name)))
        {
            tool_topic = format!("{prefix}/{}", tool.info.name);
            tool_topic.as_str()
        } else {
            page.installed.id.as_str()
        }
    } else if let Some(page) = find_pack(pages, name) {
        page.installed.id.as_str()
    } else if articles.get(&global).is_some() {
        global.as_str()
    } else if let Some((key, _)) = host_articles(articles).find(|(_, page)| {
        page.keywords
            .iter()
            .any(|word| word.eq_ignore_ascii_case(topic))
    }) {
        key
    } else {
        let mut choices = host_articles(articles)
            .map(|(key, _)| key)
            .chain(pages.iter().map(|p| p.installed.id.as_str()));
        choices
            .find(|key| one_edit(topic, key))
            .or_else(|| {
                host_articles(articles)
                    .find(|&(key, _)| key == prefix)
                    .map(|(key, _)| key)
            })
            .unwrap_or("index")
    };
    let message = format!("unknown help scope `{topic}`");
    let prose = format!("Unknown help topic `{topic}`. Try `{suggestion}`.");
    let mut error = Error::new(ErrorCode::InvalidValue, message, prose);
    error.facts.insert(ErrorFact::Name, Value::from(topic));
    error
}

fn one_edit(a: &str, b: &str) -> bool {
    if a.len().abs_diff(b.len()) > 1 || a.is_empty() {
        return false;
    }
    let common = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
    let (a, b) = (&a.as_bytes()[common..], &b.as_bytes()[common..]);
    match a.len().cmp(&b.len()) {
        std::cmp::Ordering::Less => a == &b[1..],
        std::cmp::Ordering::Greater => &a[1..] == b,
        std::cmp::Ordering::Equal => a.get(1..) == b.get(1..),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use runvil_engine::{engine_global_docs, engine_help};
    use runvil_plugin_sdk as sdk;
    use runvil_plugin_sys::RV_MAX_HELP;
    use runvil_types::{ErrorCode, ErrorFact};
    use serde_json::json;

    use super::{HelpPages, HelpScope, help, help_with_pages};
    use crate::{Host, PluginSet, PromptSet};

    thread_local! {static CREATED: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};}
    struct Demo<const NOTES: bool, const LINKED: bool = false>;
    impl<const NOTES: bool, const LINKED: bool> sdk::Plugin for Demo<NOTES, LINKED> {
        const NAME: &'static str = "demo";
        const VERSION: &'static str = "1";
        const PACKS: &'static [sdk::PackInfo] =
            &[
                sdk::PackInfo::new(if LINKED { "runvil/demo" } else { "acme/demo" })
                    .description("Demo tools and prelude")
                    .help(if NOTES {
                        "# Demo Prelude\n\n```lua\n# comment inside fence\ndemo.run()\n```\n"
                    } else {
                        ""
                    }),
            ];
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

    fn candidate(extra: &[(&str, &str, &str)]) -> HelpPages {
        let mut input = runvil_help_pages::embedded()
            .iter()
            .map(|(key, page)| {
                (
                    key.to_owned(),
                    format!("---\nsummary: {}\n---\n{}", json!(page.summary), page.body),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        for &(key, summary, body) in extra {
            input.insert(
                key.to_owned(),
                format!("---\nsummary: {summary}\nkeywords: [private-keyword]\n---\n{body}"),
            );
        }
        HelpPages::new(input).unwrap()
    }

    #[test]
    fn live_articles_drive_navigation_estimates_suggestions_and_aggregates() {
        let set = host_with_demo();
        let initial = candidate(&[]);
        for topic in ["index", "all", "engine", "plugins", "demo/echo", "manual"] {
            let scopes = [HelpScope::from(topic)];
            assert_eq!(
                help_with_pages(&set, &scopes, &initial).unwrap(),
                help(&set, &scopes).unwrap()
            );
        }
        let edited = candidate(&[
            ("guide/compare", "Choose a method", "# Compare"),
            ("manual/extra", "Read the rule", "# Extra rule"),
            ("plugins/ghost", "Invisible", "# Ghost"),
            ("agent/cli", "Agent only", "# Private CLI"),
        ]);
        let render = |key: &str| help_with_pages(&set, &[key.into()], &edited);
        assert_eq!(render("guide/compare").unwrap(), "# Compare");
        assert!(
            render("guide")
                .unwrap()
                .contains("`guide/compare` (~9 B) - Choose a method")
        );
        assert!(render("engine").unwrap().contains("# Extra rule"));
        let all = render("all").unwrap();
        assert!(all.contains("# Compare"));
        for hidden in ["private-keyword", "Private CLI", "# Ghost"] {
            assert!(!all.contains(hidden));
        }
        assert!(render("plugins/ghost").is_err());
        assert!(render("ghost").is_err());
        assert_eq!(
            render("private-keyword").unwrap_err().prose,
            "Unknown help topic `private-keyword`. Try `guide/compare`."
        );
        assert_eq!(
            render("guide/compre").unwrap_err().prose,
            "Unknown help topic `guide/compre`. Try `guide/compare`."
        );
        assert!(help_with_pages(&set, &["guide/compare".into()], &initial).is_err());
    }

    #[test]
    fn live_pack_cards_and_notes_never_fall_back_to_plugin_text() {
        let (set, _) = PluginSet::builder()
            .with_plugin(sdk::entry::<Demo<true, true>>)
            .build();
        let missing = help_with_pages(&set, &[], &candidate(&[])).unwrap_err();
        assert_eq!(missing.facts[&ErrorFact::Path], "plugins/demo");
        let overview = ("plugins/demo", "Candidate card", "# Candidate overview");
        let pages = candidate(&[overview]);
        let cards = help_with_pages(&set, &["plugins".into()], &pages).unwrap();
        assert!(cards.contains("Candidate card"));
        assert!(!cards.contains("Demo tools and prelude"));
        let text = help_with_pages(&set, &["runvil/demo".into()], &pages).unwrap();
        assert!(text.contains("Candidate overview"));
        assert!(text.contains("Input schema:"));
        for hidden in [
            "Candidate card",
            "Demo Prelude",
            "Returns the exact input string.",
        ] {
            assert!(!text.contains(hidden));
        }
        let notes = candidate(&[overview, ("plugins/demo/tools/echo", "Echo", "New notes")]);
        for key in ["demo/echo", "demo", "all"] {
            let text = help_with_pages(&set, &[key.into()], &notes).unwrap();
            assert!(text.contains("New notes"));
        }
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
    fn root_routes_to_directories_and_only_installed_packs_get_cards() {
        let set = host_with_demo();
        let index = help(&set, &[]).expect("index renders");
        assert_eq!(index, help(&set, &[HelpScope::Index]).unwrap());
        for key in ["manual", "guide", "reference", "plugins", "engine", "all"] {
            assert!(index.contains(&format!("`{key}`")));
        }
        assert!(!index.contains("`demo/echo`"));
        assert!(help(&set, &["agent".into()]).is_err());
        assert!(help(&set, &["agent/cli".into()]).is_err());
        let index = help(&set, &["plugins".into()]).unwrap();
        assert!(!index.contains("Input schema:"));
        assert!(index.contains("Demo tools and prelude"));
        assert!(index.contains("`acme/demo` (`uses: [acme/demo]`"));
        assert!(index.contains("`demo/echo`"));
        assert!(index.contains("Request `demo`"));
    }

    #[test]
    fn model_topic_explains_selection_inspection_and_recovery_on_its_own() {
        let set = host_with_demo();
        let topic = HelpScope::from("reference/models");
        assert!(
            help(&set, &["reference".into()])
                .unwrap()
                .contains("`reference/models`")
        );
        let text = help(&set, &[topic]).unwrap();
        assert!(text.starts_with("# `models`\n"));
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
            assert!(text.contains(example), "reference/models lacks {example}");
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
            assert_eq!(text.matches("## `reference/models`\n").count(), 1);
            assert_eq!(text.matches(example).count(), 1);
        }
    }

    #[test]
    fn individual_engine_help_pages_fit_the_help_limit() {
        let set = host_with_demo();
        for topic in engine_global_docs()
            .iter()
            .map(|(name, _)| format!("reference/{name}"))
            .chain(["manual".to_owned(), "guide/practices".to_owned()])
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
        assert!(full.contains("## `manual`"));
        assert!(full.contains("## `reference/tools`"));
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
        assert!(engine_full.contains("## `manual`"));
        for &(global, _) in engine_global_docs() {
            assert!(
                engine_full.contains(&format!("## `reference/{global}`")),
                "missing reference/{global}"
            );
        }

        let lang_only = help(&set, &[HelpScope::from("engine/language")]).expect("engine/language");
        assert_eq!(lang_only, help(&set, &["manual".into()]).unwrap());
        assert!(lang_only.starts_with(engine_help()));

        let engine_tools = help(&set, &[HelpScope::from("engine/tools")]).expect("engine/tools");
        assert_eq!(
            engine_tools,
            help(&set, &["reference/tools".into()]).unwrap()
        );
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
            combined.matches("## `manual`").count(),
            1,
            "duplicate scopes are deduplicated"
        );
        assert!(combined.contains("# `acme/demo` (`uses: [acme/demo]`)"));
    }

    #[test]
    fn unknown_scope_rejects_the_whole_request_and_suggests_a_valid_topic() {
        let set = host_with_demo();
        for bad in ["nonexistent", "engine/nonexistent"] {
            let err = help(&set, &["demo".into(), HelpScope::from(bad)])
                .expect_err("unknown scope fails");
            assert_eq!(err.code, ErrorCode::InvalidValue);
            assert!(err.prose.contains(bad));
            assert_eq!(err.facts[&ErrorFact::Name], bad);
            assert!(err.prose.contains("`index`"));
        }
    }

    #[test]
    fn misplaced_pack_and_global_names_suggest_their_actual_scopes() {
        let set = host_with_demo();
        for (bad, scope) in [
            ("other/demo", "`demo`"),
            ("demo/eco", "`demo/echo`"),
            ("models", "`reference/models`"),
            ("tasks/fanout", "`reference/tasks`"),
        ] {
            let err = help(&set, &[HelpScope::from(bad)]).unwrap_err();
            assert!(err.prose.contains(scope), "{}", err.prose);
        }
    }

    #[test]
    fn practices_is_listed_and_only_appears_once_in_combined_help() {
        let set = host_with_demo();
        assert!(
            help(&set, &["guide".into()])
                .unwrap()
                .contains("`guide/practices`")
        );
        let guide = HelpScope::from("guide/practices");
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
        assert_eq!(engine_then_all.matches("## `manual`").count(), 1);
        assert_eq!(
            engine_then_all
                .matches("`acme/demo` (`uses: [acme/demo]`)")
                .count(),
            1
        );

        let global_then_engine = help(&set, &[HelpScope::from("engine/var"), HelpScope::Engine])
            .expect("global then engine");
        assert_eq!(global_then_engine.matches("## `reference/var`").count(), 1);

        let duplicate_globals = help(
            &set,
            &[
                HelpScope::from("engine/var"),
                HelpScope::from("reference/var"),
            ],
        )
        .expect("duplicate globals");
        assert_eq!(
            duplicate_globals,
            help(&set, &["reference/var".into()]).unwrap()
        );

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
