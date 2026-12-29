//! The functions a fake Host's `RvPackNewArgs` carries: `refuse` and
//! `add_tool`, each checking what the Plugin hands it as the Harness
//! does. The checks of one tool are shared with `RV_PACK_RENDER`, whose
//! functions sit in the `render` module.

use std::ffi::c_void;

use runvil_plugin_sys::{
    RV_MAX_HELP, RV_MAX_NAME, RV_MAX_TOOL_JSON, RV_MAX_TOOL_TEXT, RV_OK, RvStatus, RvStr,
    RvToolInfo,
};

use super::session::{self, Family, Field, PACK_HELP, PACK_NEW, Shape, answer, field, shape};
use crate::ToolInfo;
use crate::names::{is_valid_name, is_valid_wire_name};

const TOOL_INFO: Shape = shape!("add_tool", "info", "RvToolInfo");
const TOOL_JSON: Field = field!("the tool's JSON", 262_144, RV_MAX_TOOL_JSON);
const HELP_TEXT: Field = field!("the help text", 131_072, RV_MAX_HELP);

/// Records the Plugin's refusal to answer a help query.
pub(super) unsafe extern "C" fn help_refuse(ctx: *mut c_void, reason: RvStr) -> RvStatus {
    session::refuse(ctx, &PACK_HELP, reason)
}

/// Records the help Markdown text a Plugin supplies to `RV_PACK_HELP`, once,
/// validated; returns `RV_OK` or `RV_ERR_MISUSE`.
pub(super) unsafe extern "C" fn set_help(ctx: *mut c_void, help: RvStr) -> RvStatus {
    answer(ctx, &PACK_HELP, |session| {
        if session.help.is_some() {
            return Err("set_help was called twice");
        }
        // SAFETY: the contract makes `help` valid for its length during this call.
        session.help = Some(unsafe { HELP_TEXT.read(help) }?);
        Ok(RV_OK)
    })
}

/// Records one generic tool with the same checks as Pack creation.
///
/// # Safety
/// `info` must be NULL or point to a readable tool with valid strings.
pub(super) unsafe extern "C" fn help_add_tool(
    ctx: *mut c_void,
    info: *const RvToolInfo,
) -> RvStatus {
    // SAFETY: the caller lends the tool for the duration of this callback.
    unsafe {
        add(
            ctx,
            &PACK_HELP,
            info,
            "two tools of one Pack help query share a name",
        )
    }
}

/// Only Pack help can list tools.
pub(super) extern "C" fn reject_tool(ctx: *mut c_void, _: *const RvToolInfo) -> RvStatus {
    answer(ctx, &PACK_HELP, |_| {
        Err("add_tool was called for a named tool")
    })
}

/// Records the Plugin's refusal to make a Pack instance.
pub(super) unsafe extern "C" fn refuse(ctx: *mut c_void, reason: RvStr) -> RvStatus {
    session::refuse(ctx, &PACK_NEW, reason)
}

/// Records one tool the instance adds, validated; returns `RV_OK` or
/// `RV_ERR_MISUSE`.
pub(super) unsafe extern "C" fn add_tool(ctx: *mut c_void, info: *const RvToolInfo) -> RvStatus {
    // SAFETY: the contract makes `info` point at a readable `RvToolInfo`
    // with valid strings during this call.
    unsafe {
        add(
            ctx,
            &PACK_NEW,
            info,
            "two tools of one Pack instance share a name",
        )
    }
}

/// Records one tool that the open call of `family` is given, validated:
/// the rules of a tool's fields are the same for `RV_PACK_NEW`, `RV_PACK_HELP` and
/// `RV_PACK_RENDER`. `twice` names a repeated name.
///
/// # Safety
/// `info` must be NULL or point at a readable `RvToolInfo` whose `json`
/// string is valid for its length, for the duration of the call.
pub(super) unsafe fn add(
    ctx: *mut c_void,
    family: &Family,
    info: *const RvToolInfo,
    twice: &'static str,
) -> RvStatus {
    answer(ctx, family, |session| {
        // SAFETY: the caller makes `info` readable if it is not NULL.
        let info = unsafe { TOOL_INFO.read(info) }?;
        if info.reserved != 0 {
            return Err("the info's reserved field is not zero");
        }
        // SAFETY: the caller makes `info.json` valid for its length.
        let raw_json = unsafe { TOOL_JSON.read(info.json) }?;
        let tool = serde_json::from_str::<ToolInfo>(&raw_json)
            .map_err(|_| "the tool's info is not valid ToolInfo JSON")?;
        validate_tool(&tool, &session.tools, twice)?;
        session.tools.push(tool);
        Ok(RV_OK)
    })
}

/// Validates a parsed [`ToolInfo`] against the contract's field rules and
/// checks that `existing` holds no tool with the same `name`.
fn validate_tool(
    tool: &ToolInfo,
    existing: &[ToolInfo],
    twice: &'static str,
) -> Result<(), &'static str> {
    if tool.name.len() > RV_MAX_NAME {
        return Err("the tool's name is longer than 64 bytes");
    }
    if !is_valid_name(&tool.name) {
        return Err("the tool's name is not one name segment, such as `fetch`");
    }
    if existing.iter().any(|held| held.name == tool.name) {
        return Err(twice);
    }
    if let Some(wire) = &tool.wire_name {
        if wire.len() > RV_MAX_NAME {
            return Err("the tool's wire name is longer than 64 bytes");
        }
        if !is_valid_wire_name(wire) {
            return Err(
                "the tool's wire name must start with an ASCII letter and hold only ASCII letters, digits, `_`, and `-`",
            );
        }
    }
    if tool.description.len() > RV_MAX_TOOL_TEXT {
        return Err("the tool's description is longer than 65536 bytes");
    }
    if tool.description.is_empty() {
        return Err("the tool's description is empty");
    }
    if !tool.input_schema.is_object() {
        return Err("the tool's input schema is not a JSON object");
    }
    if let Some(schema) = &tool.output_schema {
        if !schema.is_object() {
            return Err("the tool's output schema is not a JSON object");
        }
    }
    Ok(())
}

const CATALOG_METADATA: Field = field!("the catalog metadata", 8_388_608, 8_388_608);
pub(super) unsafe extern "C" fn metadata(ctx: *mut c_void, help: RvStr) -> RvStatus {
    answer(ctx, &PACK_NEW, |session| {
        if session.metadata.is_some() {
            return Err("metadata was called twice");
        }
        // SAFETY: the contract makes `help` valid for its length during this call.
        let text = unsafe { CATALOG_METADATA.read(help) }?;
        session.metadata =
            Some(serde_json::from_str(&text).map_err(|_| "invalid catalog metadata JSON")?);
        Ok(RV_OK)
    })
}

#[cfg(test)]
mod tests {
    //! The Pack functions' rules, through a raw entry point that breaks
    //! one of them at a time.

    use runvil_plugin_sys::{RV_ERR_MISUSE, RV_ERR_UNSUPPORTED, RV_OK, RvToolInfo};
    use serde_json::json;

    use crate::ToolInfo;
    use crate::entry::{rv_str, size_field};
    use crate::testing::Failure;
    use crate::testing::fixture::{self, Breach, DELETES};
    use crate::testing::session::{Verb, open};

    #[test]
    fn only_pack_help_can_list_generic_schemas() {
        let tool = ToolInfo::new("fetch", "Fetch data.", json!({}));
        let json = serde_json::to_string(&tool).unwrap();
        let info = RvToolInfo {
            size: size_field::<RvToolInfo>(),
            reserved: 0,
            json: rv_str(&json),
        };
        let (_, session) = open(Verb::PackHelp, |ctx| {
            // SAFETY: the open query lends its own context and a live tool.
            unsafe {
                assert_eq!(super::help_add_tool(ctx, &raw const info), RV_OK);
                super::help_add_tool(ctx, &raw const info)
            }
        });
        assert_eq!(session.tools, [tool]);
        assert_eq!(
            session.misuse,
            Some("two tools of one Pack help query share a name")
        );
        let (status, session) = open(Verb::PackHelp, |ctx| {
            super::reject_tool(ctx, &raw const info)
        });
        assert_eq!(status, RV_ERR_MISUSE);
        assert_eq!(session.tools, Vec::<ToolInfo>::new());
        let (status, session) = open(Verb::PackNew, |ctx| {
            // SAFETY: `info` is live; the callback must reject this verb.
            unsafe { super::help_add_tool(ctx, &raw const info) }
        });
        assert_eq!(status, RV_ERR_MISUSE);
        assert_eq!(
            session.misuse,
            Some("a help function was called outside RV_PACK_HELP")
        );
    }

    #[test]
    fn an_instance_that_follows_the_contract_is_made_and_deleted_once() {
        let loaded = fixture::load(Breach::None).unwrap();
        let pack = loaded.new_pack("acme/fixture").unwrap();
        assert_eq!(
            pack.tools(),
            [
                ToolInfo::new("tool", "A fixture tool.", json!({})).with_wire_name("Tool"),
                ToolInfo::new("other", "Another fixture tool.", json!({})).with_changes_files(true),
                ToolInfo::new("asks", "A fixture tool that reads a file.", json!({})),
                ToolInfo::new("parks", "A fixture tool that wakes nothing.", json!({})),
            ]
        );
        assert_eq!(DELETES.get(), 0);
        drop(pack);
        assert_eq!(DELETES.get(), 1);
    }

    #[test]
    fn each_breach_of_a_pack_function_is_a_recorded_misuse_and_gets_no_delete() {
        for (breach, misuse) in [
            (
                Breach::PackCtx,
                "a Pack function was handed a ctx other than the open RV_PACK_NEW call's",
            ),
            (
                Breach::ToolReserved,
                "the info's reserved field is not zero",
            ),
            (
                Breach::ToolBadJson,
                "the tool's info is not valid ToolInfo JSON",
            ),
            (
                Breach::ToolNameTooLong,
                "the tool's name is longer than 64 bytes",
            ),
            (
                Breach::ToolName,
                "the tool's name is not one name segment, such as `fetch`",
            ),
            (
                Breach::ToolTwice,
                "two tools of one Pack instance share a name",
            ),
            (
                Breach::WireName,
                "the tool's wire name must start with an ASCII letter and hold only ASCII letters, digits, `_`, and `-`",
            ),
            (
                Breach::WireNameEmpty,
                "the tool's wire name must start with an ASCII letter and hold only ASCII letters, digits, `_`, and `-`",
            ),
            (
                Breach::WireNameLeadingDigit,
                "the tool's wire name must start with an ASCII letter and hold only ASCII letters, digits, `_`, and `-`",
            ),
            (
                Breach::WireNameTooLong,
                "the tool's wire name is longer than 64 bytes",
            ),
            (Breach::NoDescription, "the tool's description is empty"),
            (
                Breach::InputSchema,
                "the tool's input schema is not a JSON object",
            ),
            (
                Breach::OutputSchema,
                "the tool's output schema is not a JSON object",
            ),
            (
                Breach::LoadFunctionInPackNew,
                "a load function was called outside RV_PLUGIN_LOAD",
            ),
        ] {
            let loaded = fixture::load(breach).unwrap();
            assert_eq!(
                loaded.new_pack("acme/fixture").unwrap_err(),
                Failure::Misused(misuse),
                "{breach:?}"
            );
            assert_eq!(DELETES.get(), 0, "{breach:?}");
        }
    }

    #[test]
    fn a_refused_instance_reports_its_reason_and_gets_no_delete() {
        let loaded = fixture::load(Breach::RefusePack).unwrap();
        assert_eq!(
            loaded.new_pack("acme/fixture").unwrap_err(),
            Failure::Refused("no instance today".to_owned())
        );
        assert_eq!(DELETES.get(), 0);
    }

    #[test]
    fn an_instance_whose_call_returns_another_status_is_rejected_with_it() {
        let loaded = fixture::load(Breach::PackStatus).unwrap();
        assert_eq!(
            loaded.new_pack("acme/fixture").unwrap_err(),
            Failure::Status(RV_ERR_UNSUPPORTED)
        );
        assert_eq!(DELETES.get(), 0);
    }

    #[test]
    #[should_panic(expected = "the Plugin inserted no Pack named acme/absent")]
    fn making_a_pack_the_plugin_never_inserted_is_the_tests_own_fault() {
        let loaded = fixture::load(Breach::None).unwrap();
        let _pack = loaded.new_pack("acme/absent");
    }
}
