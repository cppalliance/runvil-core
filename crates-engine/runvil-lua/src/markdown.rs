//! The `markdown` Engine global: Markdown text as plain Lua tables.
//!
//! `markdown.parse(text)` reads text into a list of blocks. A block is a
//! plain record and a list is a marked list, so a parse result passes
//! `json.encode`, can be stored in `var`, and can be a `tasks.fanout`
//! collection. Each block holds its `source`, the lines it was read
//! from, and the sources of a parse are the text. `markdown.section`
//! finds the one section a path names, or one block of it that a selector
//! picks, and raises when it is not there. `markdown.section_or` is the
//! same lookup and returns nil for that miss. `markdown.select` collects
//! every block a selector matches, all of them for `*`, and
//! `markdown.render` writes the sources of blocks back as one text.
//!
//! `runvil-markdown` parses, writes, and holds the path and selector
//! grammars. This module turns its blocks into tables and writes tables
//! back, reads a list of blocks the author passes,
//! and runs the lookups over those tables. Every function is
//! pure, and a lookup returns the tables that are already inside the list
//! it was given. The `prompt` reads take the same selector and index,
//! read by [`Selection`], over the blocks of one section of the running
//! prompt.

use std::collections::HashSet;
use std::ffi::c_void;
use std::fmt::{self, Write as _};
use std::sync::Arc;

use mlua::{Function, Lua, LuaSerdeExt, LuaString, MultiValue, Table, Value};
use runvil_markdown::{
    Block, Kind, Path, Pick, Selector, Step, Writer, parse_body, pick, position,
};

use crate::error::{self, Result, author_refusal};
use crate::json::text_input_within;
use crate::order::whole_i64;
use crate::proxy::{Unsealed, unseal};
use crate::section::{LibraryKey, SectionRead, resolve_section_target};
use crate::walk_budget::{DEPTH_LIMIT, WalkBudget};

/// The most bytes `markdown.parse` accepts, sized for its Rust-heap parse
/// tree (up to ~130x input on dense heading lines).
const MARKDOWN_INPUT_LIMIT: usize = 1_048_576;

/// Installs the `markdown` table as a global.
///
/// # Errors
/// Returns a `LuaRuntime` failure if the table, its functions, or the
/// global cannot be created.
pub(crate) fn install(lua: &Lua) -> Result<()> {
    let build = || -> mlua::Result<Table> {
        let markdown = lua.create_table()?;
        markdown.raw_set("parse", lua.create_function(parse)?)?;
        markdown.raw_set(
            "section",
            lua.create_function(|lua, arguments| {
                section(lua, "markdown.section", true, arguments)
            })?,
        )?;
        markdown.raw_set(
            "section_or",
            lua.create_function(|lua, arguments| {
                section(lua, "markdown.section_or", false, arguments)
            })?,
        )?;
        markdown.raw_set("select", lua.create_function(select)?)?;
        markdown.raw_set(
            "render",
            lua.create_function(|lua, blocks: Value| render(lua, &blocks))?,
        )?;
        Ok(markdown)
    };
    let markdown = build().map_err(error::make_lua_error)?;
    lua.globals()
        .raw_set("markdown", markdown)
        .map_err(error::make_lua_error)
}

/// `markdown.parse(text)`: the blocks of `text`, as a marked list.
fn parse(lua: &Lua, text: Value) -> mlua::Result<Table> {
    const FUNCTION: &str = "markdown.parse";
    let bytes = text_input_within(text, FUNCTION, MARKDOWN_INPUT_LIMIT)?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| author_refusal(format!("{FUNCTION}: text is not valid UTF-8")))?;
    list_table(lua, &runvil_markdown::parse(text))
}

/// The selector of a lookup and the index after it.
pub(crate) struct Selection {
    /// The selector as the author wrote it.
    pub(crate) given: String,
    /// The selector.
    pub(crate) selector: Selector,
    /// The index, when there is one. It is never zero.
    pub(crate) n: Option<i64>,
}

impl Selection {
    /// Reads the `selector` and `n` arguments of `function`: none, a
    /// selector, or a selector and an index.
    pub(crate) fn read(function: &str, selector: &Value, n: &Value) -> mlua::Result<Option<Self>> {
        let refuse = |message: String| author_refusal(format!("{function}: {message}"));
        let given = match selector {
            Value::Nil if n.is_nil() => return Ok(None),
            Value::Nil => return Err(refuse("an index needs a selector before it".to_owned())),
            Value::String(given) => given.to_string_lossy(),
            other => {
                return Err(refuse(format!(
                    "selector must be a string, got {}",
                    other.type_name()
                )));
            }
        };
        let selector = Selector::parse(&given).map_err(refuse)?;
        let n = match (n, whole_i64(n)) {
            (Value::Nil, _) => None,
            (_, Some(n)) if n != 0 => Some(n),
            (Value::Integer(_) | Value::Number(_), Some(_)) => {
                return Err(refuse("index must be a nonzero integer, got 0".to_owned()));
            }
            (Value::Number(number), None) => {
                return Err(refuse(format!(
                    "index must be a nonzero integer, got {number}"
                )));
            }
            (other, _) => {
                return Err(refuse(format!(
                    "index must be a nonzero integer, got {}",
                    other.type_name()
                )));
            }
        };
        Ok(Some(Self { given, selector, n }))
    }

    /// Picks one of `lines`, the lines of the blocks the selector matched
    /// in the section `place` names: the position of the pick, or the
    /// message of a miss.
    pub(crate) fn pick(
        &self,
        place: &str,
        lines: &[Option<i64>],
    ) -> std::result::Result<Pick, String> {
        pick(&self.given, place, lines, self.n)
    }
}

/// `markdown.section(blocks, path [, selector [, n]])` and its
/// `section_or` twin.
fn section(
    lua: &Lua,
    function: &'static str,
    strict: bool,
    arguments: MultiValue,
) -> mlua::Result<Value> {
    let mut arguments = arguments.into_iter();
    let mut next = || arguments.next().unwrap_or(Value::Nil);
    let (blocks, path, selector, n) = (next(), next(), next(), next());
    let mut walk = Walk::new(lua, function);
    let given = match &path {
        Value::String(path) => path.to_string_lossy(),
        other => {
            return Err(walk.refuse(format!("path must be a string, got {}", other.type_name())));
        }
    };
    let path = Path::parse(&given).map_err(|message| walk.refuse(message))?;
    let selection = Selection::read(function, &selector, &n)?;
    let miss = |walk: &Walk<'_>, message: String| {
        if strict {
            Err(walk.refuse(message))
        } else {
            Ok(Value::Nil)
        }
    };
    let found = match sections(&mut walk, &blocks, &path)? {
        Err(number) => return miss(&walk, path.no_match(&given, number)),
        Ok(found) => found,
    };
    let section = match <[_; 1]>::try_from(found) {
        Ok([section]) => section,
        Err(found) => {
            let lines: Vec<Option<i64>> = found.iter().map(|section| section.line).collect();
            return Err(walk.refuse(Path::ambiguous(&given, &lines)));
        }
    };
    let Some(selection) = selection else {
        return Ok(Value::Table(section.found));
    };
    let members = members(&mut walk, &section.blocks, &selection.selector)?;
    let lines: Vec<Option<i64>> = members.iter().map(|block| block.line).collect();
    let place = format!("\"{}\"", given.trim());
    match selection
        .pick(&place, &lines)
        .map_err(|message| walk.refuse(message))?
    {
        Pick::Match(at) => Ok(members
            .into_iter()
            .nth(at)
            .map_or(Value::Nil, |Match { found, .. }| Value::Table(found))),
        Pick::Missing(message) => miss(&walk, message),
    }
}

/// `markdown.select(blocks, selector)`: every block `selector` matches at
/// any depth, in file order, as a new marked list of the tables
/// themselves.
fn select(lua: &Lua, (blocks, selector): (Value, Value)) -> mlua::Result<Table> {
    const FUNCTION: &str = "markdown.select";
    let mut walk = Walk::new(lua, FUNCTION);
    let Some(selection) = Selection::read(FUNCTION, &selector, &Value::Nil)? else {
        return Err(walk.refuse("selector must be a string, got nil"));
    };
    let mut kept = Vec::new();
    every(&mut walk, &blocks, &selection.selector, &mut kept)?;
    let list = lua.create_table_with_capacity(kept.len(), 0)?;
    list.set_metatable(Some(lua.array_metatable()))?;
    for (index, block) in kept.into_iter().enumerate() {
        list.raw_set(index + 1, block)?;
    }
    Ok(list)
}

/// `markdown.render(blocks)`: the `source` of every block of `blocks`, at
/// any depth and in file order, as one text.
fn render(lua: &Lua, blocks: &Value) -> mlua::Result<LuaString> {
    let mut walk = Walk::new(lua, "markdown.render");
    let mut writer = Writer::new();
    write(&mut walk, blocks, &mut writer)?;
    lua.create_string(writer.finish())
}

/// Builds the marked list of tables for `blocks`.
fn list_table(lua: &Lua, blocks: &[Block]) -> mlua::Result<Table> {
    let list = lua.create_table_with_capacity(blocks.len(), 0)?;
    list.set_metatable(Some(lua.array_metatable()))?;
    for (index, block) in blocks.iter().enumerate() {
        list.raw_set(index + 1, block_table(lua, block)?)?;
    }
    Ok(list)
}

/// Builds the table for one block.
pub(crate) fn block_table(lua: &Lua, block: &Block) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.raw_set("kind", block.kind().name())?;
    table.raw_set("line", block.line())?;
    table.raw_set("source", block.source())?;
    match block {
        Block::Frontmatter { data, .. } => table.raw_set("data", lua.to_value(data)?)?,
        Block::Section {
            level,
            title,
            blocks,
            ..
        } => {
            table.raw_set("level", *level)?;
            table.raw_set("title", title.as_str())?;
            table.raw_set("blocks", list_table(lua, blocks)?)?;
        }
        Block::Prose { text, .. } => table.raw_set("text", text.as_str())?,
        Block::Fence {
            lang, info, text, ..
        } => {
            table.raw_set("lang", lang.as_str())?;
            table.raw_set("info", info.as_str())?;
            table.raw_set("text", text.as_str())?;
        }
        Block::List { ordered, items, .. } => {
            let list = lua.create_table_with_capacity(items.len(), 0)?;
            list.set_metatable(Some(lua.array_metatable()))?;
            for (index, item) in items.iter().enumerate() {
                list.raw_set(index + 1, item.as_str())?;
            }
            table.raw_set("ordered", *ordered)?;
            table.raw_set("items", list)?;
        }
        Block::Rule { .. } => {}
    }
    Ok(table)
}

/// Writes the `source` of every block of the list `value` to `writer`, in
/// order, a section's before those of the blocks under it.
fn write(walk: &mut Walk<'_>, value: &Value, writer: &mut Writer) -> mlua::Result<()> {
    let list = walk.open(value)?;
    walk.each(&list, &mut |walk, entry| {
        let source = walk.text(&entry.field("source")?, "source")?;
        let kind = entry.string("kind")?;
        let kind = kind.as_ref().and_then(|kind| kind.to_str().ok());
        let kind = kind.as_deref().unwrap_or_default();
        writer.write(kind, &source);
        if kind == Kind::Section.name() {
            let blocks = entry.field("blocks")?;
            if !blocks.is_nil() {
                write(walk, &blocks, writer)?;
            }
        }
        Ok(())
    })?;
    walk.close();
    Ok(())
}

/// One block a lookup kept.
struct Match {
    found: Table,
    line: Option<i64>,
    blocks: Value,
    list: Option<*const c_void>,
}

/// One step of a path applied to the whole tree.
struct Search<'a> {
    step: &'a Step,
    starts: Option<&'a HashSet<*const c_void>>,
    seen: HashSet<*const c_void>,
    kept: Vec<Match>,
}

/// Finds the sections `path` names in the list `root`.
fn sections(
    walk: &mut Walk<'_>,
    root: &Value,
    path: &Path,
) -> mlua::Result<std::result::Result<Vec<Match>, usize>> {
    let mut starts: Option<HashSet<*const c_void>> = None;
    let steps = path.steps();
    for (number, step) in steps.iter().enumerate() {
        let mut search = Search {
            step,
            starts: starts.as_ref(),
            seen: HashSet::new(),
            kept: Vec::new(),
        };
        search_list(walk, root, false, true, &mut search)?;
        let mut kept = search.kept;
        if let Some(n) = step.index {
            kept = position(kept.len(), n)
                .map(|at| kept.swap_remove(at))
                .into_iter()
                .collect();
        }
        if kept.is_empty() {
            return Ok(Err(number + 1));
        }
        if number + 1 == steps.len() {
            return Ok(Ok(kept));
        }
        // Only another step needs the list pointers. Drop the table handles now.
        starts = Some(
            kept.into_iter()
                .filter_map(|section| section.list)
                .collect(),
        );
    }
    Ok(Ok(Vec::new()))
}

/// Applies one step to the list `list` and everything under it.
fn search_list(
    walk: &mut Walk<'_>,
    list: &Value,
    inside: bool,
    root: bool,
    search: &mut Search<'_>,
) -> mlua::Result<*const c_void> {
    let data = walk.open(list)?;
    let pointer = data.to_pointer();
    let here = search
        .starts
        .map_or(root, |starts| starts.contains(&pointer));
    walk.each(&data, &mut |walk, entry| {
        if !entry.is("kind", SECTION)? {
            return Ok(());
        }
        let reachable = here || (search.step.deep && inside);
        let kept = reachable
            && entry.is("title", &search.step.title)?
            && search.seen.insert(entry.found.to_pointer());
        let slot = if kept {
            search.kept.push(Match {
                found: entry.found.clone(),
                line: entry.line()?,
                blocks: Value::Nil,
                list: None,
            });
            Some(search.kept.len() - 1)
        } else {
            None
        };
        let blocks = entry.field("blocks")?;
        if !blocks.is_nil() {
            let list = search_list(walk, &blocks, inside || here, false, search)?;
            if let Some(section) = slot.and_then(|slot| search.kept.get_mut(slot)) {
                section.list = Some(list);
                section.blocks = blocks;
            }
        }
        Ok(())
    })?;
    walk.close();
    Ok(pointer)
}

/// The `kind` of a section.
const SECTION: &str = "section";

/// Whether `selector` matches the block `entry`, and whether the block
/// is a section.
fn selects(selector: &Selector, entry: &Entry) -> mlua::Result<(bool, bool)> {
    let kind = entry.string("kind")?;
    let kind = kind.as_ref().and_then(|kind| kind.to_str().ok());
    let kind = kind.as_deref().unwrap_or_default();
    let lang = match selector {
        Selector::Any | Selector::Kind(_) => None,
        Selector::Fence(_) => entry.string("lang")?,
    };
    let lang = lang.as_ref().and_then(|lang| lang.to_str().ok());
    Ok((selector.matches(kind, lang.as_deref()), kind == SECTION))
}

/// Finds the blocks `selector` matches among the direct members of the
/// list `blocks`, in order.
fn members(walk: &mut Walk<'_>, blocks: &Value, selector: &Selector) -> mlua::Result<Vec<Match>> {
    let mut kept = Vec::new();
    if blocks.is_nil() {
        return Ok(kept);
    }
    let data = walk.open(blocks)?;
    walk.each(&data, &mut |_, entry| {
        let (selected, _) = selects(selector, entry)?;
        if selected {
            kept.push(Match {
                found: entry.found.clone(),
                line: entry.line()?,
                blocks: Value::Nil,
                list: None,
            });
        }
        Ok(())
    })?;
    walk.close();
    Ok(kept)
}

/// Adds to `kept` every block `selector` matches in the list `list` and
/// under it, in file order, a section before its members.
fn every(
    walk: &mut Walk<'_>,
    list: &Value,
    selector: &Selector,
    kept: &mut Vec<Table>,
) -> mlua::Result<()> {
    let data = walk.open(list)?;
    walk.each(&data, &mut |walk, entry| {
        let (selected, section) = selects(selector, entry)?;
        if selected {
            kept.push(entry.found.clone());
        }
        if section {
            let blocks = entry.field("blocks")?;
            if !blocks.is_nil() {
                every(walk, &blocks, selector, kept)?;
            }
        }
        Ok(())
    })?;
    walk.close();
    Ok(())
}

/// One walk over a list of blocks, for one call of a `markdown` function.
struct Walk<'lua> {
    lua: &'lua Lua,
    function: &'static str,
    budget: WalkBudget,
    open: Vec<*const c_void>,
    at: Vec<usize>,
}

/// One block of a list.
struct Entry {
    found: Table,
    data: Table,
}

impl Entry {
    fn field(&self, name: &str) -> mlua::Result<Value> {
        self.data.raw_get(name)
    }

    fn string(&self, name: &str) -> mlua::Result<Option<LuaString>> {
        Ok(match self.field(name)? {
            Value::String(text) => Some(text),
            _ => None,
        })
    }

    fn is(&self, name: &str, text: &str) -> mlua::Result<bool> {
        Ok(self
            .string(name)?
            .is_some_and(|field| field.as_bytes() == text.as_bytes()))
    }

    fn line(&self) -> mlua::Result<Option<i64>> {
        Ok(whole_i64(&self.field("line")?))
    }
}

impl<'lua> Walk<'lua> {
    fn new(lua: &'lua Lua, function: &'static str) -> Self {
        Self {
            lua,
            function,
            budget: WalkBudget::for_vm(lua),
            open: Vec::new(),
            at: Vec::new(),
        }
    }

    fn refuse(&self, message: impl fmt::Display) -> mlua::Error {
        author_refusal(format!("{}: {message}", self.function))
    }

    fn charge(&mut self) -> mlua::Result<()> {
        self.budget
            .charge_node()
            .map_err(|_| self.refuse("blocks are too large to walk"))
    }

    fn charge_bytes(&mut self, count: usize) -> mlua::Result<()> {
        self.budget
            .charge_bytes(count)
            .map_err(|_| self.refuse("blocks are too large to walk"))
    }

    fn block_name(&self) -> String {
        let mut out = String::new();
        for (position, index) in self.at.iter().enumerate() {
            if position > 0 {
                out.push('.');
            }
            let _ = write!(&mut out, "blocks[{index}]");
        }
        out
    }

    fn list_name(&self) -> String {
        if self.at.is_empty() {
            "blocks".to_owned()
        } else {
            format!("{}.blocks", self.block_name())
        }
    }

    fn data(&self, table: &Table, name: &dyn Fn(&Self) -> String) -> mlua::Result<Table> {
        match unseal(self.lua, table)? {
            Unsealed::Data(data) => Ok(data),
            Unsealed::Unreadable(label) => Err(self.refuse(format!(
                "{} cannot be read ({label}); copy the fields you need into a plain table",
                name(self),
            ))),
        }
    }

    fn open(&mut self, value: &Value) -> mlua::Result<Table> {
        let Value::Table(table) = value else {
            return Err(self.refuse(format!(
                "{} must be a list of blocks, got {}",
                self.list_name(),
                value.type_name()
            )));
        };
        let data = self.data(table, &Self::list_name)?;
        if let Value::String(kind) = data.raw_get::<Value>("kind")? {
            let kind = kind.to_string_lossy();
            let got = if kind == "section" {
                "a section; pass its blocks field".to_owned()
            } else {
                format!("a {kind} block")
            };
            return Err(self.refuse(format!(
                "{} must be a list of blocks, got {got}",
                self.list_name()
            )));
        }
        let pointer = data.to_pointer();
        if self.open.contains(&pointer) {
            return Err(self.refuse(format!("{} contains itself", self.list_name())));
        }
        if self.open.len() >= DEPTH_LIMIT {
            return Err(self.refuse(format!(
                "{} is nested more than {DEPTH_LIMIT} levels deep",
                self.list_name()
            )));
        }
        self.open.push(pointer);
        Ok(data)
    }

    fn close(&mut self) {
        self.open.pop();
    }

    fn each(
        &mut self,
        list: &Table,
        visit: &mut dyn FnMut(&mut Self, &Entry) -> mlua::Result<()>,
    ) -> mlua::Result<()> {
        for index in 1.. {
            let item: Value = list.raw_get(index)?;
            self.at.push(index);
            let found = match item {
                Value::Nil => {
                    self.at.pop();
                    break;
                }
                Value::Table(found) => found,
                other => {
                    return Err(self.refuse(format!(
                        "{} must be a table, got {}",
                        self.block_name(),
                        other.type_name()
                    )));
                }
            };
            self.charge()?;
            let data = self.data(&found, &Self::block_name)?;
            visit(self, &Entry { found, data })?;
            self.at.pop();
        }
        Ok(())
    }

    fn text(&mut self, value: &Value, field: &str) -> mlua::Result<String> {
        let Value::String(text) = value else {
            return Err(self.refuse(format!(
                "{}.{field} must be a string, got {}",
                self.block_name(),
                value.type_name()
            )));
        };
        self.charge_bytes(text.as_bytes().len())?;
        match text.to_str() {
            Ok(text) => Ok(text.to_owned()),
            Err(_) => Err(self.refuse(format!("{}.{field} is not valid UTF-8", self.block_name()))),
        }
    }
}

/// Installs the `prompt` global over `read`, and hands the library
/// environment what makes a library's own `prompt`.
pub(crate) fn install_prompt_reads<R, E>(lua: &Lua, globals: &Table, read: R) -> Result<()>
where
    R: Fn(String, Option<LibraryKey>) -> std::result::Result<SectionRead, E>
        + Send
        + Sync
        + 'static,
    E: std::error::Error + Send + Sync + 'static,
{
    let read = Arc::new(read);
    let prompt = prompt_table(lua, &read, None).map_err(error::make_lua_error)?;
    globals
        .raw_set("prompt", prompt)
        .map_err(error::make_lua_error)?;
    let prompt_from = lua
        .create_function(move |lua, identity: String| {
            prompt_table(lua, &read, Some(LibraryKey::new(identity)))
        })
        .map_err(error::make_lua_error)?;
    crate::require::register_prompt(lua, prompt_from).map_err(error::make_lua_error)
}

/// Builds one `prompt` table over `read`.
fn prompt_table<R, E>(lua: &Lua, read: &Arc<R>, from: Option<LibraryKey>) -> mlua::Result<Table>
where
    R: Fn(String, Option<LibraryKey>) -> std::result::Result<SectionRead, E>
        + Send
        + Sync
        + 'static,
    E: std::error::Error + Send + Sync + 'static,
{
    let section = prompt_reader(lua, read, from.clone(), "prompt.section", true)?;
    let section_or = prompt_reader(lua, read, from, "prompt.section_or", false)?;
    let prompt = lua.create_table()?;
    prompt.raw_set("section", section)?;
    prompt.raw_set("section_or", section_or)?;
    Ok(prompt)
}

/// Builds one of the two `prompt` reads, named `function`.
fn prompt_reader<R, E>(
    lua: &Lua,
    read: &Arc<R>,
    from: Option<LibraryKey>,
    function: &'static str,
    strict: bool,
) -> mlua::Result<Function>
where
    R: Fn(String, Option<LibraryKey>) -> std::result::Result<SectionRead, E>
        + Send
        + Sync
        + 'static,
    E: std::error::Error + Send + Sync + 'static,
{
    let read = Arc::clone(read);
    lua.create_function(move |lua, (target, selector, n): (Value, Value, Value)| {
        let path = resolve_section_target(target)?;
        let selection = Selection::read(function, &selector, &n)?;
        match selection.as_ref().map(|selection| &selection.selector) {
            Some(Selector::Kind(Kind::Section)) => {
                return Err(author_refusal(format!(
                    "{function}: a section's own content has no subsections; name a subsection by its own path"
                )));
            }
            Some(Selector::Kind(Kind::Frontmatter)) => {
                return Err(author_refusal(format!(
                    "{function}: a section's own content has no frontmatter"
                )));
            }
            _ => {}
        }
        let text = match read(path.clone(), from.clone()).map_err(mlua::Error::external)? {
            SectionRead::Found(text) => text,
            SectionRead::Missing(error) if strict => return Err(mlua::Error::external(error)),
            SectionRead::Missing(_) => return Ok(Value::Nil),
        };
        let Some(selection) = selection else {
            return lua.create_string(text.markdown()).map(Value::String);
        };
        let refuse = |message: String| author_refusal(format!("{function}: {message}"));
        let first_line = usize::try_from(text.line().get()).unwrap_or(usize::MAX);
        let blocks = parse_body(text.markdown(), first_line);
        let matches: Vec<&Block> = blocks
            .iter()
            .filter(|block| selection.selector.selects(block))
            .collect();
        let lines: Vec<Option<i64>> = matches
            .iter()
            .map(|block| i64::try_from(block.line()).ok())
            .collect();
        let place = format!("section `{}`", path.trim());
        match selection.pick(&place, &lines).map_err(refuse)? {
            Pick::Match(at) => match matches.get(at) {
                Some(block) => block_table(lua, block).map(Value::Table),
                None => Ok(Value::Nil),
            },
            Pick::Missing(message) if strict => Err(refuse(message)),
            Pick::Missing(_) => Ok(Value::Nil),
        }
    })
}
