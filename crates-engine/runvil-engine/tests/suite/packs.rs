//! Handing Packs to a run.

use runvil_engine::ToolCatalog;
use runvil_engine::packs::RosterEntry;
use runvil_types::PackId;
use serde_json::json;

use super::prepare::refusal;
use super::support::{Scenario, TestResult, Tool, greeter, prompt, tool_info};

#[test]
fn two_runs_whose_params_carry_different_rosters_each_see_their_own() -> TestResult {
    let source = greeter("return tostring(tools.packs.get('kit') ~= nil)");
    let kit = PackId::parse("kit")?;
    let usable = {
        let kit = kit.clone();
        Scenario::default().params(move |ctx| {
            ctx.with_packs([(
                kit.clone(),
                RosterEntry::Usable {
                    vendor: "acme".to_owned(),
                },
            )])
        })
    };
    let unavailable = Scenario::default().params(move |ctx| {
        ctx.with_packs([(
            kit.clone(),
            RosterEntry::Unavailable {
                reason: "down".to_owned(),
            },
        )])
    });

    for (scenario, expected) in [(usable, "true"), (unavailable, "false")] {
        assert_eq!(scenario.run(&source)?.text()?, expected);
    }
    Ok(())
}

#[test]
fn a_declared_pack_the_roster_lacks_or_cannot_use_refuses_the_run() -> TestResult {
    let source = prompt("uses: [kit, web]", &[("Only", "return 'done'")]);
    let kit = PackId::parse("kit")?;
    let scenario = Scenario::default().params(move |ctx| {
        ctx.with_packs([(
            kit.clone(),
            RosterEntry::Unavailable {
                reason: "the kit server is down".to_owned(),
            },
        )])
    });
    assert_eq!(
        refusal(scenario, &source)?,
        "the environment cannot satisfy this prompt:\n\
         - missing required Pack: web\n\
         - kit is unavailable: the kit server is down (at prompt:5)"
    );
    Ok(())
}

#[test]
fn a_catalog_cannot_make_an_unavailable_pack_callable() -> TestResult {
    let kit = PackId::parse("kit")?;
    let catalog = ToolCatalog::new([
        tool_info("kit/echo", json!({"type": "object"}))?,
        tool_info("kit/list", json!({"type": "object"}))?,
    ])?;
    let scenario = || Scenario::tool(Tool::trusted_with_ops("kit/echo", vec![], "called"), []);
    let lua = "return tools.call('kit/echo', {})";
    let source = greeter(lua);
    let missing = scenario().params(|ctx| ctx.with_packs([]));
    assert_eq!(missing.run(&source)?.text()?, "called");

    for (input, expected) in [
        (
            source,
            "- the tool catalog includes tools from unavailable Pack kit: server down",
        ),
        (
            prompt("uses: [kit]", &[("Greet", lua)]),
            "- kit is unavailable: server down (at prompt:5)",
        ),
    ] {
        let id = kit.clone();
        let tools = catalog.clone();
        let down = scenario().params(move |ctx| {
            ctx.with_tools(tools.clone()).with_packs([(
                id.clone(),
                RosterEntry::Unavailable {
                    reason: "server down".to_owned(),
                },
            )])
        });
        assert_eq!(
            refusal(down, &input)?,
            format!("the environment cannot satisfy this prompt:\n{expected}")
        );
    }
    Ok(())
}
