//! Tests for the run's start checks against its params: each declared
//! Pack against the roster, the reserved Pack ids `adhoc` and `dynamic`,
//! the order of the refusal notice's lines, and the frontmatter key the
//! refusal is placed on. The model role checks sit in the execution
//! suite's `prepare` module, and the checks over the prompts a prompt
//! links in `linked`.

use std::collections::BTreeMap;
use std::sync::Arc;

use runvil_engine_types::tools::ToolCatalog;
use runvil_types::{
    ErrorCode, ErrorFact, ModelBinding, ModelCatalog, ModelId, ModelRole, ModelSelection, PackId,
    ThinkingSupport, Timestamp, ToolId,
};
use serde_json::json;

use crate::execute::{Run, RunParams, Step};
use crate::test_support::scenario::{TEST_SEED, role, test_model, test_model_with};
use runvil_lua::RosterEntry;
use runvil_prompt::Prompt;

#[path = "context-tests-linked.rs"]
mod linked;

/// The notice line of a run whose catalog or roster names the reserved
/// Pack id `reserved`.
fn reserved_line(reserved: &str) -> String {
    format!(
        "- the run's tool catalog or Pack roster names the Pack id {reserved}, \
         which the Engine reserves"
    )
}

fn id(text: &str) -> PackId {
    PackId::parse(text).expect("a static valid id")
}

/// The source of a prompt with `front` added to its frontmatter, from
/// file line 5, whose one section returns `done`.
fn source(front: &str) -> String {
    format!(
        "---\nname: t\ndescription: d\nrunvil: 0\n{front}---\n\n\
         ## Only\n\n```lua\nreturn 'done'\n```\n"
    )
}

/// A prompt with `front` added to its frontmatter, whose one section
/// returns `done`.
fn prompt(front: &str) -> Prompt {
    let source = source(front);
    Prompt::parse(&|_: &str| Ok(source.clone()), "prompt")
        .expect("the requirements test prompt parses")
}

fn params() -> RunParams {
    RunParams::new(TEST_SEED, Timestamp::UNIX_EPOCH)
}

fn catalog(ids: &[&str]) -> ToolCatalog {
    ToolCatalog::new(ids.iter().map(|tool| {
        ToolId::parse(tool)
            .expect("a static valid tool id")
            .into_tool_info(format!("{tool} tool"), json!({ "type": "object" }))
    }))
    .expect("distinct ids make a valid catalog")
}

/// The roster entry of `pack`, usable from `acme`.
fn usable(pack: &str) -> (PackId, RosterEntry) {
    (
        id(pack),
        RosterEntry::Usable {
            vendor: "acme".to_owned(),
        },
    )
}

/// The roster entry of `pack`, unavailable for `reason`.
fn unavailable(pack: &str, reason: &str) -> (PackId, RosterEntry) {
    (
        id(pack),
        RosterEntry::Unavailable {
            reason: reason.to_owned(),
        },
    )
}

/// The refusal notice the first step of a run of `prompt` over `ctx`
/// fails with, after asserting the step reported no run events, or
/// `None` when the run passes its start checks and completes.
#[track_caller]
fn refusal(prompt: Prompt, ctx: RunParams) -> Option<String> {
    let mut run = Run::new(Arc::new(prompt), "{}", ctx);
    let Step::Done { result, events, .. } = run.step() else {
        panic!("the fixture run is done at its first step");
    };
    match result {
        Ok(final_text) => {
            assert_eq!(final_text, "done");
            None
        }
        Err(error) => {
            let message = error.located_message();
            assert_eq!(error.code, ErrorCode::RequirementsUnmet, "{message}");
            assert_eq!(
                error.prose, error.message,
                "the model sees the whole notice"
            );
            assert!(
                events.is_empty(),
                "a refused run reports no run events: {events:?}"
            );
            Some(message)
        }
    }
}

#[test]
fn arguments_precede_selection_and_selection_precedes_pack_and_role_gaps() {
    let prompt = Arc::new(prompt("uses: [web]\nmodels: { writer: {} }\n"));
    let failure = |args: &str, selected_model| {
        let selection = ModelSelection {
            selected_model,
            ..Default::default()
        };
        let mut run = Run::new(
            Arc::clone(&prompt),
            args,
            params()
                .with_packs([])
                .with_models(ModelCatalog::empty(), selection),
        );
        let refusal = run.scheduler_for_test().models().unwrap_err();
        let Step::Done { result, events, .. } = run.step() else {
            panic!("startup must fail")
        };
        assert!(events.is_empty());
        assert_eq!(result.unwrap_err(), refusal);
        refusal
    };
    let missing = Some(ModelId::new("test", "missing").unwrap());
    assert_eq!(failure("[]", missing.clone()).code, ErrorCode::ArgsInvalid);
    let absent = failure("{}", missing);
    assert_eq!(absent.facts[&ErrorFact::Reason], "model_absent");
    let gaps = failure("{}", None);
    assert_eq!(gaps.facts[&ErrorFact::Reason], "packs_unavailable");
    assert_eq!(gaps.at.unwrap().start_line.get(), 5);
    assert!(
        gaps.message.find("missing required Pack: web").unwrap()
            < gaps.message.find("role 'writer'").unwrap()
    );
}

#[test]
fn argument_and_pack_refusals_keep_successfully_prepared_models() {
    let prompt = Arc::new(prompt("uses: [web]\n"));
    let saved = ModelBinding::catalog(test_model("saved"));
    for (args, expected) in [
        ("[]", ErrorCode::ArgsInvalid),
        ("{}", ErrorCode::RequirementsUnmet),
    ] {
        let roles = BTreeMap::from([(ModelRole::default_role(), saved.render_info())]);
        let mut run = Run::new(
            Arc::clone(&prompt),
            args,
            params().with_packs([]).with_roles(roles),
        );
        let models = run.scheduler_for_test().models().unwrap();
        assert_eq!(models.rebind(&saved).unwrap(), saved);
        let Step::Done { result, events, .. } = run.step() else {
            panic!("startup must fail")
        };
        assert_eq!(result.unwrap_err().code, expected);
        assert!(events.is_empty());
    }
}

#[test]
fn a_catalog_or_roster_naming_a_reserved_pack_id_refuses_the_run_naming_the_id_once() {
    for reserved in ["adhoc", "dynamic", "engine"] {
        let (grab, put) = (format!("{reserved}/grab"), format!("{reserved}/put"));
        let cases = [
            (
                "the catalog",
                params().with_tools(catalog(&["web/fetch", &grab, &put])),
            ),
            ("the usable roster", params().with_packs([usable(reserved)])),
            (
                "the unavailable roster",
                params().with_packs([unavailable(reserved, "the server is down")]),
            ),
        ];
        for (named_by, ctx) in cases {
            assert_eq!(
                refusal(prompt(""), ctx),
                Some(format!(
                    "the environment cannot satisfy this prompt:\n{}",
                    reserved_line(reserved)
                )),
                "{named_by} names {reserved}"
            );
        }
    }
}

#[test]
fn params_naming_both_reserved_pack_ids_list_them_sorted_each_once() {
    // Two catalog tools and the roster all name `dynamic`.
    let ctx = params()
        .with_tools(catalog(&[
            "dynamic/search",
            "web/fetch",
            "adhoc/grab",
            "dynamic/call",
        ]))
        .with_packs([
            usable("dynamic"),
            unavailable("adhoc", "the server is down"),
        ]);
    assert_eq!(
        refusal(prompt(""), ctx),
        Some(format!(
            "the environment cannot satisfy this prompt:\n{}\n{}",
            reserved_line("adhoc"),
            reserved_line("dynamic")
        ))
    );
}

#[test]
fn params_naming_no_reserved_pack_id_pass_the_start_checks() {
    let ctx = params()
        .with_tools(catalog(&["web/fetch", "dynamics/search", "adhoc2/grab"]))
        .with_packs([usable("web"), unavailable("mcp", "the server is down")]);
    assert_eq!(refusal(prompt(""), ctx), None);
}

#[test]
fn a_declared_pack_the_roster_lists_as_unavailable_is_refused_with_its_reason_not_as_missing() {
    let ctx = params().with_packs([unavailable("web", "the network is off")]);
    assert_eq!(
        refusal(prompt("uses: [web]\n"), ctx),
        Some(
            "the environment cannot satisfy this prompt:\n\
             - web is unavailable: the network is off (at prompt:5)"
                .to_owned()
        )
    );
}

#[test]
fn declared_packs_the_roster_lacks_are_missing_and_list_before_the_unavailable_ones() {
    let ctx = params().with_packs([
        unavailable("web", "the network is off"),
        unavailable("mcp", "the server is down"),
        usable("kit"),
    ]);
    assert_eq!(
        refusal(prompt("uses: [web, other, kit, mcp, gone]\n"), ctx),
        Some(
            "the environment cannot satisfy this prompt:\n\
             - missing required Pack: other\n\
             - missing required Pack: gone\n\
             - web is unavailable: the network is off\n\
             - mcp is unavailable: the server is down (at prompt:5)"
                .to_owned()
        ),
        "each kind of gap lists in declaration order"
    );
}

#[test]
fn a_run_given_no_roster_checks_no_declared_pack_and_an_empty_roster_lacks_every_one() {
    assert_eq!(
        refusal(prompt("uses: [web]\n"), params()),
        None,
        "a run given no roster checks no declared Pack"
    );
    assert_eq!(
        refusal(prompt("uses: [web]\n"), params().with_packs([])),
        Some(
            "the environment cannot satisfy this prompt:\n- missing required Pack: web (at prompt:5)"
                .to_owned()
        ),
        "an empty roster is a roster"
    );
}

#[test]
fn a_short_context_does_not_mask_a_separate_caller_setting_failure() {
    use runvil_types::{ModelBindingOptions, ModelCatalog, ModelSelection};

    let model = test_model_with("small", 4096, ThinkingSupport::Switchable)
        .with_effort_levels(vec!["low".into()]);
    let selection = ModelSelection {
        selected_model: None,
        roles: BTreeMap::from([(
            role("writer"),
            runvil_types::RoleAssignment::Scalar(runvil_types::ModelRoleMember {
                id: model.id().clone(),
                options: ModelBindingOptions::new().with_effort("high"),
            }),
        )]),
    };
    let message = refusal(
        prompt("models:\n  writer: { min_context: 8192 }\n"),
        params().with_models(ModelCatalog::new([model]).unwrap(), selection),
    )
    .unwrap();
    assert!(message.contains("provides 4096"), "{message}");
    assert!(message.contains("effort high unavailable"), "{message}");
}

#[test]
fn the_notice_lists_missing_then_unavailable_packs_then_reserved_ids_then_model_lines() {
    let ctx = params()
        .with_tools(catalog(&["adhoc/grab"]))
        .with_packs([unavailable("kit", "the kit server is down")])
        .with_roles(BTreeMap::from([(
            ModelRole::default_role(),
            test_model_with("small", 32_000, ThinkingSupport::Switchable),
        )]));
    let reserved = reserved_line("adhoc");
    let expected = [
        "the environment cannot satisfy this prompt:",
        "- missing required Pack: web",
        "- kit is unavailable: the kit server is down",
        &reserved,
        "- role 'strong': requires a context of at least 200000 tokens; \
         the model filling it provides 32000 (at prompt:5)",
    ];
    let source =
        "uses: [kit, web]\nmodels: { strong: { min_context: 200000, fallback: default } }\n";
    assert_eq!(refusal(prompt(source), ctx), Some(expected.join("\n")));
}

#[test]
fn the_refusal_is_placed_on_the_key_of_the_first_gap_the_prompt_caused() {
    // `models:` is file line 5 and `uses:` file line 6.
    let source = "models: { strong: { min_context: 200000, fallback: default } }\nuses: [web]\n";
    let small = BTreeMap::from([(
        ModelRole::default_role(),
        test_model_with("small", 32_000, ThinkingSupport::Switchable),
    )]);
    let no_default = BTreeMap::from([(
        role("strong"),
        test_model_with("big", 200_000, ThinkingSupport::Switchable),
    )]);
    for (ctx, suffix, why) in [
        (
            params().with_packs([]).with_roles(small.clone()),
            Some(" (at prompt:6)"),
            "a Pack line lists before a model line",
        ),
        (
            params()
                .with_tools(catalog(&["adhoc/grab"]))
                .with_roles(small),
            Some(" (at prompt:5)"),
            "the reserved id lists first but is the caller's gap",
        ),
        (
            params()
                .with_tools(catalog(&["adhoc/grab"]))
                .with_roles(no_default),
            None,
            "a reserved id and a role map with no default are both the caller's",
        ),
    ] {
        let message = refusal(prompt(source), ctx).expect("the run is refused");
        assert_eq!(
            message.find(" (at ").map(|at| &message[at..]),
            suffix,
            "{why}: {message}"
        );
    }

    // Block-style `models:` places a role refusal on that exact role's line.
    // Line 5: `models:`
    // Line 6: `  default: { min_context: 4096 }`
    // Line 7: `  strong: { min_context: 200000, fallback: default }`
    let block_source = "models:\n  default: { min_context: 4096 }\n  strong: { min_context: 200000, fallback: default }\n";
    let small = BTreeMap::from([(
        ModelRole::default_role(),
        test_model_with("small", 32_000, ThinkingSupport::Switchable),
    )]);
    let message = refusal(prompt(block_source), params().with_roles(small))
        .expect("strong min_context refusal is returned");
    assert_eq!(
        message.find(" (at ").map(|at| &message[at..]),
        Some(" (at prompt:7)"),
        "expected refusal on strong's exact line 7, got {message}"
    );
}

#[test]
fn bound_non_default_role_requirements_are_checked_even_when_default_is_absent() {
    let source = "models:\n  fast: { min_context: 200000 }\n";
    let fast_only = BTreeMap::from([(
        role("fast"),
        test_model_with("small-fast", 32_000, ThinkingSupport::Switchable),
    )]);
    let message = refusal(prompt(source), params().with_roles(fast_only))
        .expect("fast min_context refusal is returned even without default");
    assert!(message.contains("role 'fast'"), "{message}");
    assert_eq!(
        message.find(" (at ").map(|at| &message[at..]),
        Some(" (at prompt:6)"),
        "expected refusal on fast's exact line 6, got {message}"
    );
}
