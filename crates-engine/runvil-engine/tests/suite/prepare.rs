//! A run's start: a real file two runs share, the caller's tool catalog,
//! and model roles, whose requirements the run's first step checks. The
//! start-check refusals that reach Engine-only items sit in
//! `runvil-runtime`'s own suite.

use runvil_engine::ToolCatalog;
use runvil_engine::vfs::{Origin, RealBackend, VfsRef};
use runvil_types::{ErrorCode, ModelRole, ThinkingSupport, ToolDescriptor, ToolOutput};

use super::support::{Scenario, TempRoot, TestResult, Tool, model, prompt, tool_info};

/// The located refusal notice of `scenario`'s run of `source`, after
/// checking that its first step failed it as `RequirementsUnmet`,
/// reporting no event and issuing no effect.
pub(super) fn refusal(scenario: Scenario, source: &str) -> TestResult<String> {
    let trace = scenario.run(source)?;
    let error = trace.error()?;
    let message = error.located_message();
    assert_eq!(error.code, ErrorCode::RequirementsUnmet, "{message}");
    assert!(
        trace.events.is_empty(),
        "a refused run reports no events: {:?}",
        trace.events
    );
    assert!(trace.effects.is_empty(), "a refused run issues nothing");
    Ok(message)
}

#[test]
fn two_runs_writing_the_same_real_file_through_one_handle_both_write_and_the_later_write_stays()
-> TestResult {
    let temp = TempRoot::new("two_runs_writing_the_same_real_file_through_one_handle_both_write");
    let vfs = VfsRef::builder()
        .mount("/", RealBackend::rooted(temp.path())?)
        .build();
    let (run_a, run_b) = (vfs.clone(), vfs);
    let access_a = run_a.acquire(Origin::new("run-a"))?;
    access_a.write("/shared.txt", b"from a")?;
    let access_b = run_b.acquire(Origin::new("run-b"))?;
    assert_eq!(access_b.read("/shared.txt")?, b"from a");
    access_b.write("/shared.txt", b"from b")?;
    assert_eq!(access_a.read("/shared.txt")?, b"from b");
    let shared = temp.path().join("shared.txt");
    let bytes = std::fs::read(&shared).map_err(|e| format!("read {}: {e}", shared.display()))?;
    assert_eq!(bytes, b"from b", "the later write is the content");
    Ok(())
}

#[test]
fn missing_default_stays_unbound_while_explicit_roles_resolve() -> TestResult {
    let strong = model("strong-model", 200_000, ThinkingSupport::Switchable)?;
    let strong_role = ModelRole::new("strong")?;
    let explicit = prompt(
        "models: { strong: {} }",
        &[("Only", "return models.get('strong').model_id")],
    );
    assert_eq!(
        Scenario::default()
            .roles([(strong_role.clone(), strong.clone())])
            .run(&explicit)?
            .text()?,
        "strong-model"
    );
    let implicit = prompt(
        "models: { strong: {} }",
        &[("Only", "return models.current().model_id")],
    );
    assert_eq!(
        Scenario::default()
            .roles([(strong_role, strong)])
            .run(&implicit)?
            .error()?
            .code,
        runvil_types::ErrorCode::ModelRequired
    );
    Ok(())
}

/// `scenario` with its catalog replaced by one that holds `info` alone.
fn over_catalog(scenario: Scenario, info: &ToolDescriptor) -> TestResult<Scenario> {
    let catalog = ToolCatalog::new([info.clone()])?;
    Ok(scenario.params(move |ctx| ctx.with_tools(catalog.clone())))
}

#[test]
fn a_run_calls_its_tools_as_the_caller_supplied_catalog_describes_them() -> TestResult {
    let info = tool_info(
        "web/fetch",
        serde_json::json!({"type": "object", "properties": {"url": {"type": "string"}}}),
    )?
    .with_structured_output(true);
    let fetch = Tool {
        id: "web/fetch",
        ops: Vec::new(),
        changes_files: false,
        handler: Box::new(|_| Ok(ToolOutput::trusted(r#"{"title":"Ada"}"#))),
    };
    let scenario = over_catalog(Scenario::tool(fetch, []), &info)?;
    let lua = "return tools.call('web/fetch', { url = 'https://example.com' }).title";
    let source = prompt("uses: [web]", &[("Only", lua)]);
    assert_eq!(scenario.run(&source)?.text()?, "Ada");
    Ok(())
}
