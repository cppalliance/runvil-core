//! Capabilities observed by a section, independent of its current selection.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, btree_map::Entry};
use std::fmt;
use std::num::NonZeroU32;

use mlua::{Lua, UserDataFields, Value};
use runvil_types::{
    ContextWindowLayout, Error, ErrorCode, ErrorFact, ModelBinding, ModelDescriptor, ModelTarget,
    ThinkingSupport, with_fact,
};

use super::LuaModelHandle;
use crate::error::{Result, make_internal_error};
use crate::proxy::read_only_proxy;

#[derive(Debug, PartialEq, Eq)]
enum Capability {
    Nil,
    Tokens(NonZeroU32),
    Text(String),
    Flag(bool),
    Voices(Vec<String>),
    Levels(Vec<String>),
    Budget { min: u32, max: u32 },
}

fn descriptor(binding: &ModelBinding) -> Cow<'_, ModelDescriptor> {
    match binding.catalog_info() {
        Some(info) => Cow::Borrowed(info),
        None => Cow::Owned(binding.render_info()),
    }
}

// Registration and comparison use the same Lua projections. Check in this
// order even when the section read fields in a different order.
type Getter = (&'static str, fn(&ModelBinding) -> Capability);
const GETTERS: &[Getter] = &[
    ("context", |binding| {
        binding
            .context()
            .map_or(Capability::Nil, Capability::Tokens)
    }),
    ("context_kind", |binding| {
        let info = descriptor(binding);
        info.context().map_or(Capability::Nil, |_| {
            let layout = match info.controls.context_kind {
                ContextWindowLayout::Shared => "shared",
                ContextWindowLayout::Independent => "independent",
            };
            Capability::Text(layout.into())
        })
    }),
    ("max_output", |binding| {
        binding
            .max_output()
            .map_or(Capability::Nil, Capability::Tokens)
    }),
    ("kind", |binding| {
        descriptor(binding).kind().map_or(Capability::Nil, |kind| {
            Capability::Text(kind.as_str().into())
        })
    }),
    ("images", |binding| {
        descriptor(binding)
            .images()
            .map_or(Capability::Nil, Capability::Flag)
    }),
    ("voices", |binding| {
        Capability::Voices(descriptor(binding).voices.clone())
    }),
    ("thinking_mode", |binding| {
        descriptor(binding)
            .thinking()
            .map_or(Capability::Nil, |mode| {
                let support = match mode {
                    ThinkingSupport::Always => "always",
                    ThinkingSupport::Never => "never",
                    ThinkingSupport::Switchable => "switchable",
                };
                Capability::Text(support.into())
            })
    }),
    ("effort_levels", |binding| {
        let info = descriptor(binding);
        if info.thinking().is_none() && info.effort_levels.is_empty() {
            Capability::Nil
        } else {
            Capability::Levels(info.effort_levels.clone())
        }
    }),
    ("default_effort", |binding| {
        descriptor(binding)
            .default_effort
            .clone()
            .map_or(Capability::Nil, Capability::Text)
    }),
    ("budget_range", |binding| {
        descriptor(binding)
            .controls
            .budget_range
            .as_ref()
            .map_or(Capability::Nil, |range| Capability::Budget {
                min: range.start().get(),
                max: range.end().get(),
            })
    }),
];

impl Capability {
    fn render(&self, lua: &Lua, name: &'static str) -> mlua::Result<Value> {
        let table = match self {
            Self::Nil => return Ok(Value::Nil),
            Self::Tokens(n) => return Ok(Value::Integer(i64::from(n.get()))),
            Self::Text(text) => return lua.create_string(text).map(Value::String),
            Self::Flag(flag) => return Ok(Value::Boolean(*flag)),
            Self::Voices(voices) => {
                return lua
                    .create_sequence_from(voices.iter().map(String::as_str))
                    .map(Value::Table);
            }
            Self::Levels(levels) => lua.create_sequence_from(levels.iter().map(String::as_str))?,
            Self::Budget { min, max } => {
                let bounds = lua.create_table_with_capacity(0, 2)?;
                bounds.raw_set("min", *min)?;
                bounds.raw_set("max", *max)?;
                bounds
            }
        };
        read_only_proxy(
            lua,
            Value::Table(table),
            move |_| format!("{name} is read-only"),
            name,
        )
        .map(Value::Table)
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Nil => f.write_str("nil"),
            Self::Tokens(n) => write!(f, "{n}"),
            Self::Text(text) => write!(f, "{text:?}"),
            Self::Flag(flag) => write!(f, "{flag}"),
            Self::Voices(list) | Self::Levels(list) => write!(f, "{list:?}"),
            Self::Budget { min, max } => write!(f, "{{min={min}, max={max}}}"),
        }
    }
}

// Two distinct observations suffice: no live value can agree with both.
#[derive(Debug)]
struct Observed {
    first: Capability,
    conflict: Option<Capability>,
}

#[derive(Debug, Default)]
pub(crate) struct ModelReads {
    targets: HashMap<ModelTarget, BTreeMap<&'static str, Observed>>,
}

const BORROWED: &str = "section model reads are already borrowed";

impl ModelReads {
    fn record(&mut self, target: &ModelTarget, name: &'static str, value: Capability) {
        let fields = self.targets.entry(target.clone()).or_default();
        match fields.entry(name) {
            Entry::Vacant(slot) => {
                slot.insert(Observed {
                    first: value,
                    conflict: None,
                });
            }
            Entry::Occupied(mut slot) => {
                let read = slot.get_mut();
                if read.conflict.is_none() && read.first != value {
                    read.conflict = Some(value);
                }
            }
        }
    }

    pub(crate) fn check(lua: &Lua, binding: &ModelBinding) -> Result<()> {
        let reads = lua
            .try_app_data_ref::<Self>()
            .map_err(|_| make_internal_error(BORROWED))?
            .ok_or_else(|| make_internal_error("section model reads were not installed"))?;
        let Some(fields) = reads.targets.get(binding.target()) else {
            return Ok(());
        };
        for &(name, project) in GETTERS {
            let Some(read) = fields.get(name) else {
                continue;
            };
            let live = project(binding);
            if read.first != live || read.conflict.is_some() {
                return Err(changed(binding.target(), name, read, &live));
            }
        }
        Ok(())
    }
}

fn changed(target: &ModelTarget, name: &str, read: &Observed, live: &Capability) -> Error {
    let label = match target {
        ModelTarget::RoleMember { id, .. } => {
            format!("{} ({}/{})", target.to_alias(), id.server(), id.name())
        }
        _ => target.to_alias(),
    };
    let observed = match &read.conflict {
        Some(other) => format!("{} and {other}", read.first),
        None => read.first.to_string(),
    };
    with_fact(
        Error::from_text(
            ErrorCode::RequirementsUnmet,
            format!(
                "model '{label}' capability '{name}' changed: observed {observed}, live {live}"
            ),
        ),
        ErrorFact::Reason,
        "capability_changed",
    )
}

pub(super) fn add_fields<F: UserDataFields<LuaModelHandle>>(fields: &mut F) {
    for &(name, project) in GETTERS {
        fields.add_field_method_get(name, move |lua, handle| {
            let binding = handle.binding();
            let value = project(binding);
            // A failed allocation or proxy construction is not an observation.
            let rendered = value.render(lua, name)?;
            // A handle may also be inspected on a standalone Lua state.
            if let Some(mut reads) = lua
                .try_app_data_mut::<ModelReads>()
                .map_err(|_| mlua::Error::external(make_internal_error(BORROWED)))?
            {
                reads.record(binding.target(), name, value);
            }
            Ok(rendered)
        });
    }
}
