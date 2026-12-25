//! The pick of each run's Packs: every installed Pack is in every run,
//! whatever its vendor and whatever the prompt declares, the declared
//! ones first; a bare entry means the runvil Pack of its id; an entry the
//! pick cannot resolve is on the roster with its reason or, with none,
//! left off it, and keeps the Pack another vendor installed under its
//! Pack id out of the run; the Host refuses at parse only a declared Pack
//! not installed or inserted unavailable; and the ready wait covers every
//! Pack the run holds, keying each failure by FQN.

use super::*;
use crate::packs::wait_ready;

fn vendors(poop_ready: &str) -> PackSet {
    host(&[
        (info("runvil/web"), offering(&["web/fetch"])),
        (
            info("acme/poop"),
            json!({ "tools": [tool("poop/scoop")], "ready": poop_ready }),
        ),
    ])
}

#[test]
fn pick_includes_all_installed_packs_with_declared_first_and_consistent_roster() {
    let host = vendors("ready");
    assert_eq!(catalog_ids(&host, &prompt("")), ["poop/scoop", "web/fetch"]);
    assert_eq!(usable(&host, &prompt("")), ["poop", "subagents", "web"]);

    for (uses, fqns) in [
        (
            "",
            ["acme/poop", "runvil/subagents", "runvil/user", "runvil/web"],
        ),
        (
            "uses:\n  - acme/poop\n",
            ["acme/poop", "runvil/subagents", "runvil/user", "runvil/web"],
        ),
        (
            "uses:\n  - web\n",
            ["runvil/web", "acme/poop", "runvil/subagents", "runvil/user"],
        ),
        (
            "uses:\n  - user\n  - web\n  - acme/poop\n",
            ["runvil/user", "runvil/web", "acme/poop", "runvil/subagents"],
        ),
    ] {
        let (made, unresolved) = make(&host, &prompt(uses), false);
        let picked_fqns: Vec<&str> = made.iter().map(|m| m.info.fqn.as_ref()).collect();
        assert_eq!(picked_fqns, fqns, "{uses:?}");
        assert!(unresolved.is_empty(), "{unresolved:?}");
    }

    let plain = begin(&host, BTreeMap::new(), &prompt(""));
    for uses in [
        "uses:\n  - web\n",
        "uses:\n  - acme/poop\n",
        "uses:\n  - acme/poop\n  - web\n  - subagents\n",
    ] {
        let run = begin(&host, BTreeMap::new(), &prompt(uses));
        assert_eq!(run.roster, plain.roster, "{uses:?}");
        assert_eq!(snapshot_ids(&run), snapshot_ids(&plain), "{uses:?}");
        let linked_run = begin(&host, BTreeMap::new(), &linking("", &[("review.md", uses)]));
        assert_eq!(linked_run.roster, plain.roster, "linked: {uses:?}");
        assert_eq!(
            snapshot_ids(&linked_run),
            snapshot_ids(&plain),
            "linked: {uses:?}"
        );
    }
}

#[test]
fn unresolved_uses_entries_update_roster_exclude_conflicting_pack_ids_and_report_refusals() {
    let host = vendors("ready");
    for (uses, expected_catalog, expected_refusal) in [
        (
            "uses:\n  - acme/web\n",
            &["poop/scoop"][..],
            "the environment cannot satisfy this prompt:\n\
             - web is unavailable: acme/web is not installed (at prompt:5)",
        ),
        (
            "uses:\n  - poop\n",
            &["web/fetch"][..],
            "the environment cannot satisfy this prompt:\n\
             - poop is unavailable: poop means runvil/poop, which is not installed; \
             write acme/poop to use that Pack (at prompt:5)",
        ),
        (
            "uses:\n  - nope\n  - acme/gone\n",
            &["poop/scoop", "web/fetch"][..],
            "the environment cannot satisfy this prompt:\n\
             - missing required Pack: nope\n\
             - gone is unavailable: acme/gone is not installed (at prompt:5)",
        ),
    ] {
        let decl = prompt(uses);
        let run = begin(&host, BTreeMap::new(), &decl);
        assert_eq!(snapshot_ids(&run), expected_catalog, "{uses:?}");
        assert_eq!(refusal(&run, &decl), expected_refusal, "{uses:?}");
    }

    // Absent pack stays off roster while factory-refused pack is on roster with its reason
    let mixed = host_with(vec![
        (PackInfo::new("acme/broken"), backed(None)),
        (info("acme/fine"), listed(Value::Null)),
    ]);
    let decl = prompt("uses:\n  - absent\n  - acme/fine\n  - acme/broken\n");
    let run = begin(&mixed, BTreeMap::new(), &decl);
    assert_eq!(run.roster.get(&name("absent")), None);
    assert_eq!(
        refusal(&run, &decl),
        "the environment cannot satisfy this prompt:\n\
         - missing required Pack: absent\n\
         - broken is unavailable: backed needs a backend, and it was handed none \
         (at prompt:5)"
    );
}

#[test]
fn check_declared_reports_uninstalled_and_inserted_unavailable_packs_only() {
    let mut registry = PackRegistry::new();
    for (fqn, factory) in [
        ("runvil/web", listed(Value::Null)),
        ("acme/poop", listed(Value::Null)),
        ("acme/broken", backed(None)),
    ] {
        registry.insert(info(fqn), factory).unwrap();
    }
    registry
        .insert_unavailable(
            info("acme/offline"),
            Error::from_text(ErrorCode::ToolOther, "offline takes no configuration"),
        )
        .unwrap();
    let host = PackSet::new(registry, &[]);
    let declares = prompt(
        "uses:\n  - web\n  - nope\n  - acme/gone\n  - poop\n  - acme/broken\n  - acme/offline\n",
    );
    let error = host
        .check_declared(&declares, &HostAttachments::default())
        .expect_err("refused");
    assert_eq!(
        error.message,
        "the environment cannot satisfy this prompt:\n\
         - nope is unavailable: runvil/nope is not installed\n\
         - gone is unavailable: acme/gone is not installed\n\
         - poop is unavailable: poop means runvil/poop, which is not installed; write acme/poop to use that Pack\n\
         - offline is unavailable: offline takes no configuration"
    );

    let failing_ready = vendors("fails");
    assert!(
        failing_ready
            .check_declared(
                &prompt("uses:\n  - web\n  - acme/poop\n"),
                &HostAttachments::default()
            )
            .is_ok()
    );
    assert!(
        failing_ready
            .check_declared(&prompt(""), &HostAttachments::default())
            .is_ok()
    );
}

fn waits<'a>(host: &'a PackSet, prompt: &Prompt) -> Option<BTreeMap<&'a str, String>> {
    let (mut made, _) = make(host, prompt, false);
    let ready = wait_ready(&mut made, &CancelHandle::new())
        .now_or_never()
        .filter(|&ok| ok)?;
    let _ = ready;
    Some(
        made.into_iter()
            .filter(|m| m.info.fqn.as_ref() != "runvil/user")
            .filter_map(|m| Some((m.info.fqn.as_ref(), m.pack.err()?)))
            .collect(),
    )
}

#[test]
fn ready_wait_covers_every_pack_the_run_holds_and_isolates_failures_by_fqn() {
    let pends = vendors("pends");
    for uses in ["", "uses:\n  - web\n", "uses:\n  - acme/poop\n"] {
        assert!(waits(&pends, &prompt(uses)).is_none(), "{uses:?}");
    }
    assert_eq!(
        waits(&pends, &prompt("uses:\n  - poop\n")),
        Some(BTreeMap::new())
    );
    assert_eq!(waits(&vendors("ready"), &prompt("")), Some(BTreeMap::new()));

    let fails = vendors("fails");
    for uses in ["", "uses:\n  - web\n", "uses:\n  - acme/poop\n"] {
        let p = prompt(uses);
        let (mut made, unresolved) = make(&fails, &p, false);
        assert!(
            wait_ready(&mut made, &CancelHandle::new())
                .now_or_never()
                .unwrap()
        );
        let run = RunPacks::snapshot(&p, made, unresolved, PluginRuns::default());
        assert_eq!(
            run.roster.get(&name("poop")),
            Some(&unavailable_for("poop will not be ready")),
            "{uses:?}"
        );
        assert_eq!(run.roster.get(&name("web")), Some(&usable_from("runvil")));
        assert_eq!(snapshot_ids(&run), ["web/fetch"]);
    }
}
