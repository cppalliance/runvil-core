//! Pack name validation and first-winner rules at installation.
use super::{PackTable, PluginSlot};
use runvil_plugin::PackDescriptor;
use runvil_types::{Error, ErrorCode, ErrorFact};
use serde_json::Value;

/// Asserts `result` refuses the insert of `fqn` for `reason`, with its
/// message as its prose, and returns the message.
#[track_caller]
fn refused(result: Result<(), Error>, reason: &str, fqn: &str) -> String {
    let error = result.expect_err("the insert must be refused");
    assert_eq!(error.code, ErrorCode::InvalidValue, "{error:?}");
    assert_eq!(
        error.facts.get(&ErrorFact::Reason),
        Some(&Value::from(reason)),
        "{error:?}"
    );
    assert_eq!(
        error.facts.get(&ErrorFact::Name),
        Some(&Value::from(fqn)),
        "{error:?}"
    );
    assert_eq!(error.prose, error.message, "{error:?}");
    error.message
}

/// The FQN of the built-in that reserves the subagents name.
const SUBAGENTS: &str = "runvil/subagents";

/// The FQN of the built-in that marks a prompt that needs a human.
const USER: &str = "runvil/user";
fn fixture(fqn: &str) -> PackDescriptor {
    PackDescriptor {
        fqn: fqn.into(),
        description: "".into(),
        prelude: None,
        help: None,
    }
}

#[test]
fn winners_keep_their_slots_in_fqn_order() {
    let mut packs = PackTable::default();
    assert!(packs.installed.is_empty());
    packs.insert(&fixture("tests/web"), PluginSlot(0)).unwrap();
    packs
        .insert(&fixture("acme/search"), PluginSlot(1))
        .unwrap();
    refused(
        packs.insert(&fixture("tests/web"), PluginSlot(2)),
        "duplicate_pack",
        "tests/web",
    );
    let entries: Vec<_> = packs
        .installed
        .values()
        .map(|pack| (pack.info.fqn.as_ref(), pack.slot.0))
        .collect();
    assert_eq!(entries, [("acme/search", 1), ("tests/web", 0)]);
}

#[test]
fn add_refuses_an_fqn_that_is_not_a_vendor_name_pair() {
    for bad in [
        "web",
        "acme/web/extra",
        "/web",
        "acme/",
        "Acme/web",
        "acme/Web",
    ] {
        refused(
            PackTable::default().insert(&fixture(bad), PluginSlot(0)),
            "invalid_fqn",
            bad,
        );
    }
}

#[test]
fn add_refuses_a_pack_taking_a_builtins_pack_id() {
    let mut packs = PackTable::default();
    for (fqn, id, builtin) in [
        ("acme/subagents", "subagents", SUBAGENTS),
        ("acme/user", "user", USER),
        (SUBAGENTS, "subagents", SUBAGENTS),
        (USER, "user", USER),
    ] {
        let message = refused(
            packs.insert(&fixture(fqn), PluginSlot(0)),
            "pack_id_taken",
            fqn,
        );
        assert_eq!(
            message,
            format!(
                "Pack `{fqn}` cannot take the Pack id {id}, which the built-in Pack `{builtin}` \
                 holds"
            )
        );
        assert!(
            packs.lookup(fqn).is_none(),
            "the refused {fqn} is not in the set"
        );
    }
}

#[test]
fn add_refuses_a_pack_taking_a_reserved_pack_id_from_any_vendor() {
    for (fqn, reserved) in [
        ("acme/adhoc", "adhoc"),
        ("runvil/adhoc", "adhoc"),
        ("acme/dynamic", "dynamic"),
        ("runvil/dynamic", "dynamic"),
        ("acme/engine", "engine"),
        ("runvil/engine", "engine"),
    ] {
        let mut packs = PackTable::default();
        let message = refused(
            packs.insert(&fixture(fqn), PluginSlot(0)),
            "reserved_pack_id",
            fqn,
        );
        assert!(
            message.contains(&format!("the Pack id {reserved},")),
            "{message}"
        );
        assert!(
            packs.lookup(fqn).is_none(),
            "the refused {fqn} is not in the set"
        );
    }
}

#[test]
fn add_refuses_a_pack_whose_id_another_vendor_holds_naming_the_holder() {
    for (first, second) in [("runvil/web", "acme/web"), ("acme/web", "runvil/web")] {
        let mut packs = PackTable::default();
        packs.insert(&fixture(first), PluginSlot(0)).unwrap();
        let message = refused(
            packs.insert(&fixture(second), PluginSlot(0)),
            "pack_id_taken",
            second,
        );
        assert_eq!(
            message,
            format!("Pack `{second}` cannot take the Pack id web, which `{first}` holds")
        );
        assert_eq!(packs.lookup("web").unwrap().info.fqn.as_ref(), first);
    }
}
