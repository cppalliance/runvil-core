//! The `tools` namespace: offering, adhoc tools, invocation, and counts.
//!
//! One Lua table holds every tool operation, mirroring the `models.*`
//! namespacing of model operations. The shared [`ToolSet`] holds the run
//! catalog, every catalog tool's `ToolDescriptor` by id. The model sees only
//! wire names, as `ToolDescriptor::effective_wire_name` gives them, such as `web_fetch`. Lua
//! names a tool by its id (`web/fetch`) or by its tool object, and a Pack
//! by its id (`web`) or its Pack object, never by a global. `adhoc`
//! defines a prompt-author Lua function as a tool of the adhoc Pack,
//! `get` reads one tool object by id, `packs` reads the Pack objects,
//! `offer` and `offer_dynamic` remember tools and Packs for the section's
//! Static Set and Dynamic Set, `call` dispatches a tool by id or object
//! (installed by the coroutine shim chunk, since dispatch suspends), and
//! `stats` is the read-only view of the
//! section's call counts: a total, and counts per Pack and per tool by id.
//! Offering a tool the run does not hold is a hard error, and so is every
//! offer once the section's first loop round froze its sets. The
//! installation logic sits here, out of the VM driver; the VM only calls
//! the installers in setup order.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::ops::Bound;
use std::sync::Arc;

use mlua::{
    AnyUserData, Function, Lua, LuaSerdeExt, LuaString, MultiValue, Table, UserData,
    UserDataFields, UserDataMethods, Value, Variadic,
};
use runvil_types::{
    PackId, ToolDescriptor, ToolId, is_alias, validate_name_segment, validate_tool_schema,
};
use serde_json::{Value as Json, json};

use crate::bindings::{
    AdhocTools, DiscoveryTool, OFFERS_POISONED, OfferMode, OfferTarget, Offers, RosterEntry,
    ToolBinding, ToolCallCounts, ToolSet,
};
use crate::error::{self, Result};
use crate::json::to_json;
use crate::messages::MessageList;
use crate::order::{FirstRefusal, listed};
use crate::packs::{
    ADHOC_ID, ADHOC_PACK, LuaPackHandle, install_pack_list, install_pack_objects, is_adhoc,
    pack_object,
};
use crate::proxy::{
    add_frozen_guard, key_text, quoted, read_only_walk, registry_object, view_data,
};
use crate::walk_budget::{HELD_KEY_LIMIT, TooLarge, WalkBudget};

/// The registry key of the VM's adhoc-tool handler table.
const ADHOC_HANDLERS_REGISTRY: &str = "runvil.tools.adhoc_handlers";

/// The registry key of the VM's tool-object table: one object per tool,
/// keyed by id.
const TOOL_OBJECTS_REGISTRY: &str = "runvil.tools.objects";

/// The prefix of a `tools.adhoc` JSON Schema `parameters` table that has no
/// JSON form.
const PARAMETERS_NOT_JSON: &str = "tools.adhoc: parameters schema cannot be encoded as JSON";

/// What the short form says when its conversion goes past the budget.
const PARAMETERS_TOO_LARGE: &str = "tools.adhoc: parameters are too large to convert";

/// The four types a parameter of the short form can have.
const PARAMETER_TYPES: [&str; 4] = ["string", "integer", "number", "boolean"];

/// Reads the handler `tools.adhoc` registered under the wire name `name`
/// from the VM's handler table.
pub(crate) fn adhoc_handler(lua: &Lua, name: &str) -> mlua::Result<Function> {
    let handlers: Option<Table> = lua.named_registry_value(ADHOC_HANDLERS_REGISTRY)?;
    let handler = match handlers {
        Some(handlers) => handlers.raw_get::<Value>(name)?,
        None => Value::Nil,
    };
    match handler {
        Value::Function(handler) => Ok(handler),
        _ => Err(mlua::Error::external(error::make_internal_error(
            "an adhoc tool answer names a registered handler",
        ))),
    }
}

/// Installs the tool and Pack APIs into one section VM.
pub(crate) fn install_tools(
    lua: &Lua,
    globals: &Table,
    set: &Arc<ToolSet>,
    offers: &Offers,
    adhoc_tools: &AdhocTools,
    list: &MessageList,
) -> Result<()> {
    let tools = lua.create_table().map_err(error::make_lua_error)?;
    install_tool_objects(lua, set)?;
    let names = install_pack_objects(lua, set, adhoc_tools)?;
    install_pack_list(lua, &tools, names)?;
    let offering = Offering {
        set: Arc::clone(set),
        offers: Arc::clone(offers),
        adhoc: adhoc_tools.clone(),
        list: list.clone(),
    };
    install_offer(lua, &tools, "offer", OfferMode::Static, &offering)?;
    install_offer(lua, &tools, "offer_dynamic", OfferMode::Dynamic, &offering)?;

    lua.set_named_registry_value(
        ADHOC_HANDLERS_REGISTRY,
        lua.create_table().map_err(error::make_lua_error)?,
    )
    .map_err(error::make_lua_error)?;
    let adhoc = adhoc_tools.clone();
    let adhoc_offers = Arc::clone(offers);
    let adhoc_list = list.clone();
    let define = lua
        .create_function(move |lua, args: MultiValue| {
            let mut args = args.into_iter();
            let attrs = match args.next().unwrap_or(Value::Nil) {
                Value::Table(attrs) => attrs,
                other => {
                    return Err(mlua::Error::external(format!(
                        "tools.adhoc takes an attrs table first, got {}",
                        other.type_name()
                    )));
                }
            };
            let handler = match args.next().unwrap_or(Value::Nil) {
                Value::Function(handler) => handler,
                other => {
                    return Err(mlua::Error::external(format!(
                        "tools.adhoc takes the tool's function second, got {}",
                        other.type_name()
                    )));
                }
            };
            if let Some(extra) = args.next() {
                return Err(mlua::Error::external(format!(
                    "tools.adhoc takes two arguments, got extra {}",
                    extra.type_name()
                )));
            }
            let (name, id, info, stop) = adhoc_info(lua, &attrs, &adhoc)?;
            let info = Arc::new(info);
            let binding = ToolBinding::new(&name, id, Arc::clone(&info)).with_stop(stop);
            let handlers: Table = lua.named_registry_value(ADHOC_HANDLERS_REGISTRY)?;
            handlers.raw_set(name.as_str(), handler)?;
            let objects: Table = lua.named_registry_value(TOOL_OBJECTS_REGISTRY)?;
            let object =
                lua.create_userdata(LuaToolHandle::new(binding.id().clone(), info, stop))?;
            let id = binding.id().to_string();
            objects.raw_set(id.as_str(), object.clone())?;
            if let Err(error) = adhoc.register(binding) {
                handlers.raw_set(name, Value::Nil)?;
                objects.raw_set(id.as_str(), Value::Nil)?;
                return Err(mlua::Error::external(error));
            }
            if adhoc_list.rendered_tools().is_none()
                && let Some(counts) = lua.app_data_ref::<ToolCallCounts>()
            {
                let adhoc_offered = adhoc_offers
                    .lock()
                    .map_err(|_| {
                        mlua::Error::external(error::make_internal_error(OFFERS_POISONED))
                    })?
                    .iter()
                    .any(|(target, _)| matches!(target, OfferTarget::Pack(pack) if is_adhoc(pack)));
                if adhoc_offered {
                    counts.ensure(&id).map_err(mlua::Error::external)?;
                }
            }
            Ok(object)
        })
        .map_err(error::make_lua_error)?;
    tools.set("adhoc", define).map_err(error::make_lua_error)?;
    install_tool_get(lua, &tools)?;

    globals
        .raw_set("tools", tools)
        .map_err(error::make_lua_error)
}

/// Reads `tools.adhoc`'s attrs as the tool's wire name, id, info, and `stop`
/// flag.
fn adhoc_info(
    lua: &Lua,
    attrs: &Table,
    adhoc: &AdhocTools,
) -> mlua::Result<(String, ToolId, ToolDescriptor, bool)> {
    let attrs = &view_data(lua, attrs)?;
    let mut unknown = FirstRefusal::default();
    for pair in attrs.pairs::<Value, Value>() {
        let (key, _) = pair?;
        let known = matches!(&key, Value::String(text)
            if text == "name" || text == "description" || text == "parameters" || text == "stop");
        if !known {
            let shown = match &key {
                Value::String(text) => quoted(&text.as_bytes()),
                other => key_text(other),
            };
            unknown.refuse(key, shown);
        }
    }
    // lint-allow(flattened-error): FirstRefusal::into_result returns a String key description
    unknown.into_result().map_err(|key| {
        mlua::Error::external(format!(
            "tools.adhoc: unknown key {key:?}; accepted keys are name, description, parameters, stop"
        ))
    })?;
    let attr_text = |key: &str| -> mlua::Result<LuaString> {
        match attrs.raw_get::<Value>(key)? {
            Value::String(text) => Ok(text),
            Value::Nil => Err(mlua::Error::external(format!(
                "tools.adhoc: {key:?} is required"
            ))),
            other => Err(mlua::Error::external(format!(
                "tools.adhoc: {key:?} must be a string, got {}",
                other.type_name()
            ))),
        }
    };
    let name = attr_text("name")?;
    let name = match name.to_str() {
        Ok(text) if is_alias(&text) => text.to_owned(),
        _ => {
            return Err(mlua::Error::external(format!(
                "tools.adhoc: invalid name {:?}: expected [A-Za-z][A-Za-z0-9_-]{{0,63}}",
                quoted(&name.as_bytes())
            )));
        }
    };
    if DiscoveryTool::ALL
        .iter()
        .any(|tool| tool.wire_name() == name)
    {
        return Err(mlua::Error::external(format!(
            "tools.adhoc: the name {name:?} is reserved for a discovery tool; pick another name"
        )));
    }
    let description = attr_text("description")?.to_string_lossy();
    let id =
        ToolId::parse(&format!("{ADHOC_PACK}/{}", name.to_ascii_lowercase())).map_err(|error| {
            mlua::Error::external(
                error::make_internal_error("an adhoc tool's id is a tool id").with_cause(&error),
            )
        })?;
    if adhoc
        .by_wire_name(&name)
        .map_err(mlua::Error::external)?
        .is_some()
    {
        return Err(mlua::Error::external(format!(
            "tools.adhoc name {name:?} is already registered"
        )));
    }
    if let Some(holder) = adhoc.by_id(&id).map_err(mlua::Error::external)? {
        return Err(mlua::Error::external(format!(
            "tools.adhoc name {name:?} has the id {id}, which {:?} already holds",
            holder.alias()
        )));
    }
    let stop = match attrs.raw_get::<Value>("stop")? {
        Value::Nil => false,
        Value::Boolean(stop) => stop,
        other => {
            return Err(mlua::Error::external(format!(
                "tools.adhoc: \"stop\" must be a boolean, got {}",
                other.type_name()
            )));
        }
    };
    let parameters = match attrs.raw_get::<Value>("parameters")? {
        Value::Nil => json!({ "type": "object", "properties": {}, "required": [] }),
        Value::Table(parameters) => {
            let parameters = view_data(lua, &parameters)?;
            match parameters.raw_get::<Value>("type")? {
                Value::String(kind) if kind == "object" => {
                    to_json(lua, PARAMETERS_NOT_JSON, false, &Value::Table(parameters))?
                }
                _ => adhoc_params_schema(lua, &parameters)?,
            }
        }
        other => {
            return Err(mlua::Error::external(format!(
                "tools.adhoc: parameters must be a table, got {}",
                other.type_name()
            )));
        }
    };
    validate_tool_schema(&name, &parameters)
        // lint-allow(flattened-error): validate_tool_schema returns a String reason with no source chain
        .map_err(|error| mlua::Error::external(format!("tools.adhoc: {error}")))?;
    let info = id
        .clone()
        .into_tool_info(description, parameters)
        .with_wire_name(&name);
    Ok((name, id, info, stop))
}

/// One tool as Lua sees it: `id`, `description`, `parameters`, `pack`,
/// `model_only_call`, and `stop`, all read-only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LuaToolHandle {
    id: ToolId,
    info: Arc<ToolDescriptor>,
    stop: bool,
}

impl LuaToolHandle {
    /// Builds the object for a tool from its canonical id, shared info, and
    /// `stop` flag.
    #[must_use]
    pub(crate) fn new(id: ToolId, info: Arc<ToolDescriptor>, stop: bool) -> Self {
        Self { id, info, stop }
    }

    /// Returns the tool's canonical id, which the object stands for.
    #[must_use]
    pub(crate) fn id(&self) -> &ToolId {
        &self.id
    }
}

impl UserData for LuaToolHandle {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("id", |_, this| Ok(this.id.to_string()));
        fields.add_field_method_get("description", |_, this| Ok(this.info.description.clone()));
        fields.add_field_method_get("parameters", |lua, this| {
            lua.to_value(&this.info.input_schema)
        });
        fields.add_field_method_get("model_only_call", |_, this| Ok(this.info.model_only_call));
        fields.add_field_method_get("stop", |_, this| Ok(this.stop));
        fields.add_field_method_get("pack", |lua, this| {
            pack_object(lua, &this.id.pack().to_string())
        });
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        add_frozen_guard(methods, "Tool objects");
    }
}

/// The VM's tool object for the id `id`, or `None` when the run catalog
/// has no such tool and no adhoc tool holds that id.
pub(crate) fn tool_object(lua: &Lua, id: &str) -> mlua::Result<Option<AnyUserData>> {
    registry_object(lua, TOOL_OBJECTS_REGISTRY, id)
}

/// Builds the VM's tool-object table over the run catalog.
fn install_tool_objects(lua: &Lua, set: &ToolSet) -> Result<()> {
    let objects = lua.create_table().map_err(error::make_lua_error)?;
    for (id, info) in set.catalog().tools() {
        let object = lua
            .create_userdata(LuaToolHandle::new(id.clone(), Arc::clone(info), false))
            .map_err(error::make_lua_error)?;
        objects
            .raw_set(id.to_string(), object)
            .map_err(error::make_lua_error)?;
    }
    lua.set_named_registry_value(TOOL_OBJECTS_REGISTRY, objects)
        .map_err(error::make_lua_error)
}

/// Installs `tools.get(id)`.
fn install_tool_get(lua: &Lua, tools: &Table) -> Result<()> {
    let get = lua
        .create_function(|lua, id: Value| match id {
            Value::String(id) => tool_object(lua, &error::utf8_text(&id, "tools.get id")?),
            other => Err(mlua::Error::external(format!(
                "tools.get takes a tool id, got {}",
                other.type_name()
            ))),
        })
        .map_err(error::make_lua_error)?;
    tools.set("get", get).map_err(error::make_lua_error)
}

/// Resolves the tool a script's `tools.call` names to its id.
pub(crate) fn tool_id(value: &Value) -> mlua::Result<String> {
    match value {
        Value::String(text) => {
            let name = text.to_string_lossy();
            if name.contains('/') {
                Ok(name)
            } else {
                Err(mlua::Error::external(format!(
                    "tools.call: {name:?} is not a tool id"
                )))
            }
        }
        Value::UserData(object) => {
            if let Ok(handle) = object.borrow::<LuaToolHandle>() {
                return Ok(handle.id().to_string());
            }
            Err(mlua::Error::external(
                "tools.call takes a tool id or a tool object, got userdata".to_owned(),
            ))
        }
        other => Err(mlua::Error::external(format!(
            "tools.call takes a tool id or a tool object, got {}",
            other.type_name()
        ))),
    }
}

/// Resolves the tool a model-issued call names: the wire name the model
/// sent, verbatim.
pub(crate) fn model_tool_name(value: &Value) -> mlua::Result<String> {
    match value {
        Value::String(text) => Ok(text.to_string_lossy()),
        other => Err(mlua::Error::external(format!(
            "a model-issued tool call names a tool by its wire name, got {}",
            other.type_name()
        ))),
    }
}

/// Builds the JSON Schema `parameters` object from the short form of a
/// `tools.adhoc` `parameters` table.
fn adhoc_params_schema(lua: &Lua, params: &Table) -> mlua::Result<Json> {
    let too_large = |_: TooLarge| mlua::Error::external(PARAMETERS_TOO_LARGE);
    let mut budget = WalkBudget::for_vm(lua);
    let mut properties = Some(serde_json::Map::new());
    let mut refused = FirstRefusal::default();
    for pair in params.pairs::<Value, Value>() {
        let (key, spec) = pair?;
        budget.charge_node().map_err(too_large)?;
        let param = (|| -> mlua::Result<std::result::Result<(LuaString, Json), mlua::Error>> {
            let Value::String(name) = &key else {
                return Ok(Err(mlua::Error::external(format!(
                    "tools.adhoc: a parameter's name must be a string, got {}",
                    key.type_name()
                ))));
            };
            budget
                .charge_bytes(name.as_bytes().len())
                .map_err(too_large)?;
            let shown = || quoted(&name.as_bytes());
            if name.to_str().is_err() {
                return Ok(Err(mlua::Error::external(format!(
                    "tools.adhoc: param {:?} has a name that is not valid UTF-8",
                    shown()
                ))));
            }
            let declared = match spec {
                Value::String(ty) => Some((ty, None)),
                Value::Table(spec) => {
                    let spec = view_data(lua, &spec)?;
                    let mut ty: Option<LuaString> = None;
                    let mut description: Option<LuaString> = None;
                    let mut valid = true;
                    for pair in spec.pairs::<Value, Value>() {
                        let (entry_key, value) = pair?;
                        match (entry_key, value) {
                            (Value::Integer(1), Value::String(value)) => ty = Some(value),
                            (Value::Integer(2), Value::String(value)) => description = Some(value),
                            _ => {
                                valid = false;
                                break;
                            }
                        }
                    }
                    if valid {
                        ty.map(|ty| (ty, description))
                    } else {
                        None
                    }
                }
                _ => None,
            };
            let Some((ty, description)) = declared else {
                return Ok(Err(mlua::Error::external(format!(
                    "tools.adhoc: param {:?} must be a type string or a {{type, description}} array",
                    shown()
                ))));
            };
            budget
                .charge_bytes(ty.as_bytes().len())
                .map_err(too_large)?;
            let Some(ty) = PARAMETER_TYPES
                .into_iter()
                .find(|known| ty.as_bytes() == known.as_bytes())
            else {
                return Ok(Err(mlua::Error::external(format!(
                    "tools.adhoc: param {:?} has unsupported type {:?}: \
                     expected \"string\", \"integer\", \"number\", or \"boolean\"",
                    shown(),
                    quoted(&ty.as_bytes())
                ))));
            };
            let mut property = json!({ "type": ty });
            if let Some(description) = &description {
                budget
                    .charge_bytes(description.as_bytes().len())
                    .map_err(too_large)?;
                if description.to_str().is_err() {
                    return Ok(Err(mlua::Error::external(format!(
                        "tools.adhoc: param {:?} has a description that is not valid UTF-8",
                        shown()
                    ))));
                }
                property["description"] = Json::String(description.to_string_lossy());
            }
            Ok(Ok((name.clone(), property)))
        })()?;
        match param {
            Ok((name, schema)) => {
                if let Some(properties) = &mut properties {
                    properties.insert(name.to_string_lossy(), schema);
                }
            }
            Err(refusal) => {
                properties = None;
                refused.refuse(key, refusal);
            }
        }
    }
    refused.into_result()?;
    let properties = properties.unwrap_or_default();
    let required: Vec<Json> = properties.keys().cloned().map(Json::String).collect();
    let mut schema = serde_json::Map::with_capacity(3);
    schema.insert("type".to_owned(), Json::String("object".to_owned()));
    schema.insert("properties".to_owned(), Json::Object(properties));
    schema.insert("required".to_owned(), Json::Array(required));
    Ok(Json::Object(schema))
}

/// The refusal of an offer verb once the section's sets are frozen,
/// after the verb's name.
const TOOL_LIST_FIXED: &str = "the section's tool list is fixed at its first models.loop round; \
                               make every offer before the first loop, or offer in another \
                               section";

/// What an offer verb checks its entries against and records into.
#[derive(Clone)]
struct Offering {
    set: Arc<ToolSet>,
    offers: Offers,
    adhoc: AdhocTools,
    list: MessageList,
}

/// Installs the offer verb `tools.<key>` on `tools`, recording under `mode`.
fn install_offer(
    lua: &Lua,
    tools: &Table,
    key: &'static str,
    mode: OfferMode,
    offering: &Offering,
) -> Result<()> {
    let verb = format!("tools.{key}");
    let offering = offering.clone();
    let offer = lua
        .create_function(move |lua, args: Variadic<Value>| {
            if offering.list.rendered_tools().is_some() {
                return Err(mlua::Error::external(format!("{verb}: {TOOL_LIST_FIXED}")));
            }
            let targets = offering.targets(lua, &verb, args)?;
            if let Some(counts) = lua.app_data_ref::<ToolCallCounts>() {
                // Only a new counter needs to keep a key. Reuse the lookup
                // buffer across all tools and Packs in this offer.
                let mut key = String::new();
                let mut ensure = |id: &ToolId| {
                    key.clear();
                    let _ = write!(&mut key, "{id}");
                    counts.ensure(&key)
                };
                for target in &targets {
                    match target {
                        OfferTarget::Tool(id) => {
                            ensure(id).map_err(mlua::Error::external)?;
                        }
                        OfferTarget::Pack(pack) if is_adhoc(pack) => {
                            offering
                                .adhoc
                                .for_each_id(&mut ensure)
                                .map_err(mlua::Error::external)?;
                        }
                        OfferTarget::Pack(pack) => {
                            for (id, _) in offering.set.catalog().tools() {
                                if pack.contains(id) {
                                    ensure(id).map_err(mlua::Error::external)?;
                                }
                            }
                        }
                    }
                }
            }
            let mut offers = offering
                .offers
                .lock()
                .map_err(|_| mlua::Error::external(error::make_internal_error(OFFERS_POISONED)))?;
            for target in targets {
                let entry = (target, mode);
                if !offers.contains(&entry) {
                    offers.push(entry);
                }
            }
            Ok(())
        })
        .map_err(error::make_lua_error)?;
    tools.set(key, offer).map_err(error::make_lua_error)
}

impl Offering {
    fn targets(
        &self,
        lua: &Lua,
        verb: &str,
        args: Variadic<Value>,
    ) -> mlua::Result<Vec<OfferTarget>> {
        let mut args = args.into_iter();
        let Some(target) = args.next() else {
            return Ok(Vec::new());
        };
        if let Some(extra) = args.next() {
            return Err(mlua::Error::external(format!(
                "{verb} takes one tool or Pack, or an array of them, got extra {}",
                extra.type_name()
            )));
        }
        match target {
            Value::Table(table) => {
                let (entries, len) = array(lua, verb, &table)?;
                let mut targets = Vec::with_capacity(len);
                for index in 1..=len {
                    let entry: Value = entries.raw_get(index)?;
                    targets.push(self.target(lua, verb, &entry, Some(index))?);
                }
                Ok(targets)
            }
            single => Ok(vec![self.target(lua, verb, &single, None)?]),
        }
    }

    fn target(
        &self,
        lua: &Lua,
        verb: &str,
        entry: &Value,
        index: Option<usize>,
    ) -> mlua::Result<OfferTarget> {
        match entry {
            Value::String(text) => match text.to_str() {
                Ok(name) => self.named(lua, verb, &name),
                Err(_) => self.named(lua, verb, &text.to_string_lossy()),
            },
            Value::UserData(object) => {
                if let Ok(tool) = object.borrow::<LuaToolHandle>() {
                    let id = tool.id();
                    if ADHOC_ID.contains(id) {
                        if self
                            .adhoc
                            .by_id(id)
                            .map_err(mlua::Error::external)?
                            .is_some()
                        {
                            return Ok(OfferTarget::Tool(id.clone()));
                        }
                        return Err(mlua::Error::external(format!(
                            "{verb}: {:?} is not a tool in this run",
                            id.to_string()
                        )));
                    }
                    return Ok(OfferTarget::Tool(id.clone()));
                }
                if let Ok(pack) = object.borrow::<LuaPackHandle>() {
                    return Ok(OfferTarget::Pack(pack.name().clone()));
                }
                Err(make_wrong_type_error(verb, entry, index))
            }
            other => Err(make_wrong_type_error(verb, other, index)),
        }
    }

    fn named(&self, lua: &Lua, verb: &str, name: &str) -> mlua::Result<OfferTarget> {
        if name.contains('/') {
            let known = match ToolId::parse(name) {
                Ok(id) if ADHOC_ID.contains(&id) => self
                    .adhoc
                    .by_id(&id)
                    .map_err(mlua::Error::external)?
                    .is_some()
                    .then_some(id),
                Ok(id) => self.set.catalog().get(&id).is_some().then_some(id),
                Err(_) => None,
            };
            return known.map(OfferTarget::Tool).ok_or_else(|| {
                mlua::Error::external(format!("{verb}: {name:?} is not a tool in this run"))
            });
        }
        if let Ok(pack) = PackId::parse(name) {
            if let Some(RosterEntry::Unavailable { reason }) = self.set.roster().get(&pack) {
                return Err(mlua::Error::external(format!(
                    "{verb}: the {pack} Pack is unavailable in this run: {reason}"
                )));
            }
            if pack_object(lua, name)?.is_some() {
                return Ok(OfferTarget::Pack(pack));
            }
        }
        let hint = match self.wire_named(name)? {
            Some(id) => format!(" (did you mean '{id}'?)"),
            None => String::new(),
        };
        Err(mlua::Error::external(format!(
            "{verb}: no Pack named {name:?} in this run; declare it under uses: to require \
             it, or offer it only when tools.packs.get({name:?}) returns it{hint}"
        )))
    }

    fn wire_named(&self, name: &str) -> mlua::Result<Option<ToolId>> {
        if let Some((id, _)) = self
            .set
            .catalog()
            .tools()
            .iter()
            .find(|(_, info)| info.effective_wire_name() == name)
        {
            return Ok(Some(id.clone()));
        }
        Ok(self
            .adhoc
            .by_wire_name(name)
            .map_err(mlua::Error::external)?
            .map(|binding| binding.id().clone()))
    }
}

/// The entries of the array `table`, held in a Lua list so Rust holds one
/// reference rather than one per entry.
fn array(lua: &Lua, verb: &str, table: &Table) -> mlua::Result<(Table, usize)> {
    let data = view_data(lua, table)?;
    let has_len = data == *table
        && match table.metatable() {
            Some(metatable) => match metatable.raw_get::<Value>("__len")? {
                Value::Nil => false,
                Value::Function(_) => true,
                other => {
                    let kind = other.type_name();
                    return Err(mlua::Error::external(format!(
                        "{verb} takes an array, got a table whose __len is of type {kind}, not a function"
                    )));
                }
            },
            None => false,
        };
    let table = &data;
    let len = if has_len {
        table.len()?
    } else {
        i64::try_from(listed(table)?).unwrap_or(i64::MAX)
    };
    let count = usize::try_from(len).unwrap_or(if len > 0 { usize::MAX } else { 0 });
    if count > HELD_KEY_LIMIT {
        return Err(mlua::Error::external(format!(
            "{verb} takes an array of at most {HELD_KEY_LIMIT} entries, got {len}"
        )));
    }
    let entries = lua.create_table()?;
    let mut end = 0usize;
    for (index, key) in (1..=count).zip(1_i64..) {
        let mut entry = table.raw_get::<Value>(key)?;
        if entry.is_nil() {
            entry = table.get(key)?;
        }
        match entry {
            Value::Nil => break,
            Value::Table(_) => return Err(make_wrong_type_error(verb, &entry, Some(index))),
            _ => {
                end = index;
                entries.raw_set(index, entry)?;
            }
        }
    }
    let mut outside = FirstRefusal::default();
    for pair in table.pairs::<Value, Value>() {
        let (key, _) = pair?;
        let inside = match key {
            Value::Integer(index) => {
                usize::try_from(index).is_ok_and(|index| (1..=end).contains(&index))
            }
            _ => false,
        };
        if !inside {
            let shown = key_text(&key);
            outside.refuse(key, shown);
        }
    }
    // lint-allow(flattened-error): FirstRefusal::into_result returns a String key description
    outside.into_result().map_err(|key| {
        mlua::Error::external(format!(
            "{verb} takes an array, got a table with the key {key}"
        ))
    })?;
    if end < count {
        return Err(make_wrong_type_error(verb, &Value::Nil, Some(end + 1)));
    }
    Ok((entries, end))
}

/// The refusal of `entry`, at `index` of an array or alone, as a value
/// that names no tool or Pack.
fn make_wrong_type_error(verb: &str, entry: &Value, index: Option<usize>) -> mlua::Error {
    let kind = entry.type_name();
    mlua::Error::external(match index {
        Some(index) => format!(
            "{verb} takes tool ids, Pack ids, tool objects, or Pack objects in an array, \
             got {kind} at index {index}"
        ),
        None => format!(
            "{verb} takes tool ids, Pack ids, tool objects, Pack objects, or an array of \
             them, got {kind}"
        ),
    })
}

/// The path of the table itself, which its refusals open with.
const STATS: &str = "tools.stats";

/// The keys `tools.stats` holds, in key order.
const STATS_KEYS: [&str; 3] = ["packs", "tools", "total"];

/// What every read computes from: the counts, and what tells the ids Lua
/// can see from the rest.
#[derive(Debug, Clone)]
struct Stats {
    counts: ToolCallCounts,
    tool_set: Arc<ToolSet>,
    adhoc: AdhocTools,
}

/// One of the two count tables under `tools.stats`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    Packs,
    Tools,
}

impl View {
    fn path(self) -> &'static str {
        match self {
            View::Packs => "tools.stats.packs",
            View::Tools => "tools.stats.tools",
        }
    }
}

enum ToolSource {
    Catalog,
    Adhoc,
}

impl Stats {
    /// Counter keys are already text. Match the descriptor's two borrowed
    /// fields without allocating an owned ToolId for every row of a walk.
    fn source(&self, key: &str) -> Result<Option<ToolSource>> {
        let Some((pack, name)) = key.split_once('/') else {
            return Ok(None);
        };
        if key
            .split('/')
            .any(|part| validate_name_segment(part).is_err())
        {
            return Ok(None);
        }
        if self
            .tool_set
            .catalog()
            .tools()
            .iter()
            .any(|(_, info)| info.pack() == Some(pack) && info.name() == name)
        {
            return Ok(Some(ToolSource::Catalog));
        }
        Ok(self
            .adhoc
            .contains_name(pack, name)?
            .then_some(ToolSource::Adhoc))
    }

    fn visible(&self, id: &str) -> Result<bool> {
        Ok(self.source(id)?.is_some())
    }

    fn lookup(&self, counts: &BTreeMap<String, u64>, view: View, key: &str) -> Result<Option<u64>> {
        match view {
            View::Packs => Ok(pack_count(counts, key)),
            View::Tools => match counts.get(key) {
                Some(&count) if self.visible(key)? => Ok(Some(count)),
                _ => Ok(None),
            },
        }
    }

    fn next(&self, view: View, after: Option<&str>) -> Result<Option<(String, u64)>> {
        self.counts.with_lock(|counts| match view {
            View::Packs => {
                let next = counts
                    .keys()
                    .map(|id| pack_name(id))
                    .filter(|&name| after.is_none_or(|prev| name > prev))
                    .min();
                Ok(next.and_then(|name| pack_count(counts, name).map(|n| (name.to_owned(), n))))
            }
            View::Tools => {
                let start = after.map_or(Bound::Unbounded, Bound::Excluded);
                for (id, &count) in counts.range::<str, _>((start, Bound::Unbounded)) {
                    if self.visible(id)? {
                        return Ok(Some((id.clone(), count)));
                    }
                }
                Ok(None)
            }
        })
    }

    fn unseeded(&self, view: View, key: &str, counts: &BTreeMap<String, u64>) -> Result<String> {
        // Only a refusal needs the complete sorted list of seeded names.
        let mut names = Vec::new();
        for id in counts.keys() {
            match view {
                View::Packs => names.push(pack_name(id)),
                View::Tools if self.visible(id)? => names.push(id.as_str()),
                View::Tools => {}
            }
        }
        if view == View::Packs {
            names.sort_unstable();
            names.dedup();
        }
        let source = match view {
            View::Tools => self.source(key)?,
            View::Packs => None,
        };
        let hint = match source {
            Some(ToolSource::Catalog) => {
                " (a catalog tool that was neither offered in this section nor called with tools.call)"
            }
            Some(ToolSource::Adhoc) => {
                " (an adhoc tool that was neither offered in this section nor called with tools.call)"
            }
            None if names.is_empty() => "",
            None => " - check for typos or offer it with tools.offer",
        };
        Ok(format!(
            "{}: {key:?} has no seeded count; seeded names: {names:?}{hint}",
            view.path()
        ))
    }
}

fn pack_name(id: &str) -> &str {
    id.split_once('/').map_or(id, |(pack, _)| pack)
}

/// Keep a seeded zero distinct from an absent Pack.
fn pack_count(counts: &BTreeMap<String, u64>, key: &str) -> Option<u64> {
    let mut total = None;
    for (id, &count) in counts {
        if pack_name(id) == key {
            *total.get_or_insert(0) += count;
        }
    }
    total
}

/// Installs `tools.stats` over a fresh [`ToolCallCounts`] seeded with
/// `ids`, telling the ids Lua can see by `tool_set`'s run catalog and
/// `adhoc`, and returns the counts so the scheduler can increment them.
pub(crate) fn install_tool_call_counts<'a>(
    lua: &Lua,
    tool_set: &Arc<ToolSet>,
    adhoc: &AdhocTools,
    ids: impl IntoIterator<Item = &'a ToolId>,
) -> Result<ToolCallCounts> {
    let counts = ToolCallCounts::new(ids.into_iter().map(ToString::to_string));
    let stats = Stats {
        counts: counts.clone(),
        tool_set: Arc::clone(tool_set),
        adhoc: adhoc.clone(),
    };
    let tools: Table = lua
        .globals()
        .raw_get("tools")
        .map_err(error::make_lua_error)?;
    let proxy = stats_proxy(lua, &stats).map_err(error::make_lua_error)?;
    tools
        .raw_set("stats", proxy)
        .map_err(error::make_lua_error)?;
    lua.set_app_data(counts.clone());
    Ok(counts)
}

/// Builds `tools.stats` over `stats`: `packs`, `tools`, and `total`, and
/// a refusal for any other key.
fn stats_proxy(lua: &Lua, stats: &Stats) -> mlua::Result<Table> {
    let packs = view_proxy(lua, stats, View::Packs)?;
    let tools = view_proxy(lua, stats, View::Tools)?;
    let member_of = {
        let stats = stats.clone();
        move |key: &str| -> mlua::Result<Option<Value>> {
            Ok(Some(match key {
                "packs" => Value::Table(packs.clone()),
                "tools" => Value::Table(tools.clone()),
                "total" => {
                    let total = stats.counts.total().map_err(mlua::Error::external)?;
                    Value::Integer(i64::try_from(total).unwrap_or(i64::MAX))
                }
                _ => return Ok(None),
            }))
        }
    };
    let reader = member_of.clone();
    let index = lua.create_function(move |_, (_, key): (Value, Value)| {
        let member = match &key {
            Value::String(name) => match name.to_str() {
                Ok(name) => reader(&name)?,
                Err(_) => None,
            },
            _ => None,
        };
        member.ok_or_else(|| {
            mlua::Error::external(format!(
                "{STATS}: unknown key {:?}; accepted keys are total, packs, tools",
                key_text(&key)
            ))
        })
    })?;
    let step = lua.create_function(move |lua, (_, key): (Value, Value)| {
        let next = match &key {
            Value::Nil => 0,
            Value::String(name) => match name.to_str() {
                Ok(name) => STATS_KEYS
                    .iter()
                    .position(|held| *held == &*name)
                    .map_or(STATS_KEYS.len(), |at| at + 1),
                Err(_) => STATS_KEYS.len(),
            },
            _ => STATS_KEYS.len(),
        };
        match STATS_KEYS.get(next) {
            Some(name) => Ok((
                Value::String(lua.create_string(name)?),
                member_of(name)?.unwrap_or(Value::Nil),
            )),
            None => Ok((Value::Nil, Value::Nil)),
        }
    })?;
    read_only_walk(lua, index, step, STATS)
}

/// Builds the table of `view` over `stats`.
fn view_proxy(lua: &Lua, stats: &Stats, view: View) -> mlua::Result<Table> {
    let reader = stats.clone();
    let index = lua.create_function(move |_, (_, key): (Value, Value)| {
        let text = key.as_string().and_then(|name| name.to_str().ok());
        reader
            .counts
            .with_lock(|counts| {
                if let Some(name) = &text
                    && let Some(n) = reader.lookup(counts, view, name)?
                {
                    return Ok(Ok(n));
                }
                let reason = reader.unseeded(view, &key_text(&key), counts)?;
                Ok(Err(mlua::Error::external(reason)))
            })
            .map_err(mlua::Error::external)?
    })?;
    let walker = stats.clone();
    let step = lua.create_function(move |_, (_, key): (Value, Value)| {
        let next = match &key {
            Value::Nil => walker.next(view, None),
            Value::String(name) => match name.to_str() {
                Ok(after) => walker.next(view, Some(&after)),
                Err(_) => walker.next(view, Some(&name.to_string_lossy())),
            },
            _ => Ok(None),
        }
        .map_err(mlua::Error::external)?;
        Ok(next.unzip())
    })?;
    read_only_walk(lua, index, step, view.path())
}

#[cfg(test)]
#[path = "tools/tests.rs"]
mod tests;
