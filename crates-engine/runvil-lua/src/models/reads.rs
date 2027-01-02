//! Capability getters for a frozen model handle.

use std::borrow::Cow;
use std::num::NonZeroU32;

use mlua::{Lua, Table, UserDataFields, Value};
use runvil_types::{
    ContextWindowLayout, ModelBinding, ModelDescriptor, ModelWorkload, ThinkingSupport,
};

use super::LuaModelHandle;
use crate::proxy::read_only_proxy;

fn descriptor(binding: &ModelBinding) -> Cow<'_, ModelDescriptor> {
    match binding.catalog_info() {
        Some(info) => Cow::Borrowed(info),
        None => Cow::Owned(binding.render_info()),
    }
}

fn read_only(lua: &Lua, name: &'static str, table: Table) -> mlua::Result<Table> {
    read_only_proxy(
        lua,
        Value::Table(table),
        move |_| format!("{name} is read-only"),
        name,
    )
}

pub(super) fn add_fields<F: UserDataFields<LuaModelHandle>>(fields: &mut F) {
    fields.add_field_method_get("context", |_, this| {
        Ok(this.binding.context().map(NonZeroU32::get))
    });
    fields.add_field_method_get("context_kind", |_, this| {
        let info = descriptor(this.binding());
        Ok(info.context().map(|_| match info.controls.context_kind {
            ContextWindowLayout::Shared => "shared",
            ContextWindowLayout::Independent => "independent",
        }))
    });
    fields.add_field_method_get("max_output", |_, this| {
        Ok(this.binding.max_output().map(NonZeroU32::get))
    });
    fields.add_field_method_get("kind", |_, this| {
        Ok(descriptor(this.binding()).kind().map(ModelWorkload::as_str))
    });
    fields.add_field_method_get("images", |_, this| Ok(descriptor(this.binding()).images()));
    fields.add_field_method_get("voices", |lua, this| {
        let info = descriptor(this.binding());
        lua.create_sequence_from(info.voices().iter().map(String::as_str))
    });
    fields.add_field_method_get("thinking_mode", |_, this| {
        Ok(descriptor(this.binding())
            .thinking()
            .map(|mode| match mode {
                ThinkingSupport::Always => "always",
                ThinkingSupport::Never => "never",
                ThinkingSupport::Switchable => "switchable",
            }))
    });
    fields.add_field_method_get("effort_levels", |lua, this| {
        let info = descriptor(this.binding());
        if info.thinking().is_none() && info.effort_levels().is_empty() {
            return Ok(None);
        }
        let levels = lua.create_sequence_from(info.effort_levels().iter().map(String::as_str))?;
        read_only(lua, "effort_levels", levels).map(Some)
    });
    fields.add_field_method_get("default_effort", |lua, this| {
        descriptor(this.binding())
            .default_effort()
            .map(|effort| lua.create_string(effort))
            .transpose()
    });
    fields.add_field_method_get("budget_range", |lua, this| {
        let info = descriptor(this.binding());
        let Some(range) = &info.controls.budget_range else {
            return Ok(None);
        };
        let bounds = lua.create_table_with_capacity(0, 2)?;
        bounds.raw_set("min", range.start().get())?;
        bounds.raw_set("max", range.end().get())?;
        read_only(lua, "budget_range", bounds).map(Some)
    });
}
