//! Tests for `ChainState` construction, forking, task sequence seeding,
//! the model set a run binds from its filled roles, the sets each
//! prompt of a run gets, and startup requirements checking.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use runvil_engine_types::ids::{ChainId, TaskId};
use runvil_engine_types::packs::Prelude;
use runvil_lua::RosterEntry;
use runvil_prompt::Prompt;
use runvil_types::{ModelRole, PackId, ThinkingSupport, ToolId};
use serde_json::json;

use super::*;
use crate::test_support::scenario::{TEST_SEED, fresh_store_view, test_model, test_model_with};

#[path = "context-tests-requirements.rs"]
mod requirements;

fn test_prompt() -> Prompt {
    let source = "---\nname: t\ndescription: d\nrunvil: 0\n---\n\n## Only\n\ndone\n";
    Prompt::parse(&|_: &str| Ok(source.to_owned()), "prompt").expect("the test prompt parses")
}

/// The prompt `prompt`, whose frontmatter adds `front` and lists
/// `review.md`, a prompt of two sections whose frontmatter adds
/// `review`.
fn linking_prompt(front: &str, review: &str) -> Prompt {
    let main = format!(
        "---\nname: t\ndescription: d\nrunvil: 0\n{front}prompts: [review.md]\n---\n\n\
         ## Only\n\ndone\n"
    );
    let review = format!(
        "---\nname: review\ndescription: d\nrunvil: 0\n{review}---\n\n\
         ## First\n\none\n\n## Second\n\ntwo\n"
    );
    let finder = move |name: &str| -> Result<String, Error> {
        Ok(if name == "review.md" {
            review.clone()
        } else {
            main.clone()
        })
    };
    Prompt::parse(&finder, "prompt").expect("the two test prompts parse")
}

fn pack(id: &str) -> PackId {
    PackId::parse(id).expect("a static valid Pack id")
}

/// The store `ctx` holds, with the id of the chain it was made for.
#[track_caller]
fn held(ctx: &ChainState) -> &ChainStore {
    ctx.store()
        .expect("a state that has not ended holds a store")
}

/// The Pack of each prelude a section VM of `ctx`'s prompt installs,
/// in install order.
fn prelude_packs(ctx: &ChainState) -> Vec<String> {
    ctx.preludes()
        .iter()
        .map(|prelude| prelude.pack().to_string())
        .collect()
}

/// The tool-loop cap a section VM of `ctx`'s prompt gets.
fn loop_cap(ctx: &ChainState) -> usize {
    ctx.max_tool_iterations()
}

/// The `sys.section_count` a section of `ctx`'s prompt reads.
fn section_count(ctx: &ChainState) -> usize {
    ctx.section_count()
}

fn test_state(prompt: &Prompt) -> ChainState {
    state_over(
        prompt,
        RunParams::new(TEST_SEED, runvil_types::Timestamp::UNIX_EPOCH),
    )
}

/// The state a run of `prompt` assembles from `params`, as `Run::new`
/// assembles it.
fn state_over(prompt: &Prompt, params: RunParams) -> ChainState {
    ChainState::root(Arc::new(prompt.clone()), "{}", params)
}

#[test]
fn root_builds_a_context_over_the_prompt() {
    let prompt = test_prompt();
    let ctx = test_state(&prompt);
    assert_eq!(ctx.prompt().frontmatter().name(), "t");
}

#[test]
fn accessor_returns_the_run_prompt() {
    let prompt = test_prompt();
    let ctx = test_state(&prompt);
    assert_eq!(**ctx.prompt(), prompt);
}

#[test]
fn clones_share_the_prompt_allocation() {
    let ctx = test_state(&test_prompt());
    let clone = ctx.clone();
    assert!(Arc::ptr_eq(ctx.prompt(), clone.prompt()));
}

#[test]
fn derived_values_come_from_the_prompt_and_limits() {
    let prompt = test_prompt();
    let ctx = test_state(&prompt);
    assert_eq!(
        section_count(&ctx),
        runvil_prompt::detail::sections(&prompt).len()
    );
    assert_eq!(loop_cap(&ctx), 24);
}

#[test]
fn the_ceiling_caps_the_limits_default_too() {
    let limits = RunLimits {
        max_tool_iterations: NonZeroU32::new(50).expect("50 is non-zero"),
        tool_iterations_ceiling: NonZeroU32::new(10).expect("10 is non-zero"),
        ..RunLimits::default()
    };
    let ctx = state_over(
        &test_prompt(),
        RunParams::new(TEST_SEED, runvil_types::Timestamp::UNIX_EPOCH).with_limits(limits),
    );
    assert_eq!(loop_cap(&ctx), 10);
}

#[test]
fn root_holds_the_object_the_declaration_accepts() {
    let prompt = test_prompt();
    let params = RunParams::new(TEST_SEED, runvil_types::Timestamp::UNIX_EPOCH);
    let ctx = ChainState::root(Arc::new(prompt), r#"{"text":"papers"}"#, params);
    assert_eq!(**ctx.args(), json!({ "text": "papers" }));
    assert_eq!(ctx.refusal(), None, "the declaration accepts them");
}

#[test]
fn root_keeps_the_refusal_of_arguments_the_declaration_refuses() {
    let prompt = test_prompt();
    let params = RunParams::new(TEST_SEED, runvil_types::Timestamp::UNIX_EPOCH);
    let ctx = ChainState::root(Arc::new(prompt), r#"{"query":"papers"}"#, params);
    let refusal = ctx.refusal().expect("the declaration refuses them");
    assert_eq!(refusal.code, runvil_types::ErrorCode::ArgsInvalid);
    assert_eq!(refusal.at, None, "the caller's gap points at no line");
    assert_eq!(**ctx.args(), json!({}), "the state holds an empty object");
}

#[test]
fn vm_setup_hands_the_vm_the_chains_args() {
    let prompt = test_prompt();
    let ctx = test_state(&prompt).with_args(json!({ "query": "papers" }));
    assert_eq!(
        &**ctx.args(),
        &json!({ "query": "papers" }),
        "the context holds the args the chain was passed"
    );
}

#[test]
fn a_string_passed_as_a_chains_args_is_their_one_text_field() {
    let text = "chain text".to_owned();
    let original = text.as_ptr();
    let ctx = test_state(&test_prompt()).with_args(serde_json::Value::String(text));
    assert_eq!(**ctx.args(), json!({ "text": "chain text" }));
    let stored = ctx.args()["text"].as_str().expect("the text field");
    assert_eq!(stored.as_ptr(), original, "move the caller's text buffer");
}

#[test]
fn forks_swap_only_their_own_fields() {
    let ctx = test_state(&test_prompt());
    let chain = ctx.with_args(json!({ "n": 1 }));
    assert_eq!(**chain.args(), json!({ "n": 1 }));
    assert!(Arc::ptr_eq(&ctx.shared, &chain.shared));
    assert_eq!(**ctx.args(), json!({}));

    ctx.turns().store(7, Ordering::Relaxed);
    let task: TaskId = "0.4".parse().expect("a task id parses");
    let arm = ctx.with_task(task.clone(), None);
    assert!(Arc::ptr_eq(ctx.args(), arm.args()));
    assert_eq!(arm.turns().load(Ordering::Relaxed), 0);
    assert_eq!(ctx.turns().load(Ordering::Relaxed), 7);
    assert!(Arc::ptr_eq(&ctx.shared, &arm.shared));
    assert_eq!(arm.emitter().task(), &task);
    assert_eq!(ctx.emitter().task(), &TaskId::from(ChainId::root()));
}

#[test]
fn a_task_moves_supplied_text_and_leaves_the_parent_arguments_alone() {
    let parent = test_state(&test_prompt()).with_args(json!({ "n": 1 }));
    let before = Arc::strong_count(parent.args());
    let text = "worker input".to_owned();
    let buffer = text.as_ptr();
    let task = "0.1".parse().expect("a task id parses");
    let worker = parent.with_task(task, Some(serde_json::Value::String(text)));
    let stored = worker.args()["text"].as_str().expect("a text argument");
    assert_eq!(stored, "worker input");
    assert_eq!(stored.as_ptr(), buffer);
    assert_eq!(Arc::strong_count(worker.args()), 1);
    assert_eq!(Arc::strong_count(parent.args()), before);
    assert_eq!(**parent.args(), json!({ "n": 1 }));
}

#[test]
fn linked_prompts_share_one_pack_roster_even_for_undeclared_packs() {
    let prompt = linking_prompt("", "");
    let entry = RosterEntry::Unavailable {
        reason: "the server is down".to_owned(),
    };
    let params = RunParams::new(TEST_SEED, runvil_types::Timestamp::UNIX_EPOCH)
        .with_packs([(pack("web"), entry.clone())]);
    let ctx = state_over(&prompt, params);
    let linked = ctx
        .with_prompt("review.md", json!({}), ChainId::root().child(0))
        .expect("the run holds the linked prompt");
    let roster = ctx.tool_set().roster_for_test();
    assert_eq!(roster.get(&pack("web")), Some(&entry));
    assert!(std::ptr::eq(roster, linked.tool_set().roster_for_test()));
}

#[test]
fn each_prompt_of_a_run_gets_its_own_tool_set_and_preludes_and_shares_merged_models() {
    let prompt = linking_prompt(
        "uses: [web]\nmodels: { strong: { thinking: true, fallback: default } }\n",
        "uses: [kit, web]\nmodels: { fast: { thinking: false, fallback: default } }\nmax_tool_iterations: 3\n",
    );
    // The preludes come in no prompt's order, and `stray` is of a Pack
    // neither prompt declares.
    let preludes = ["web", "stray", "kit"]
        .map(|id| Prelude::new(pack(id), format!("{id}_loaded = true")))
        .to_vec();
    let ctx = state_over(
        &prompt,
        RunParams::new(TEST_SEED, runvil_types::Timestamp::UNIX_EPOCH)
            .with_roles(BTreeMap::from([(
                ModelRole::default_role(),
                test_model("m"),
            )]))
            .with_preludes(preludes),
    );
    let review = ctx
        .with_prompt("review.md", json!({}), ChainId::root().child(0))
        .expect("the run holds the prompt its prompt links");
    assert_eq!(ctx.prompt().file(), "prompt");
    assert_eq!(review.prompt().file(), "review.md");
    assert_eq!(ctx.tool_set().declared(), [pack("web")]);
    assert_eq!(review.tool_set().declared(), [pack("kit"), pack("web")]);
    let thinking = |ctx: &ChainState, name: &str| {
        let set = ctx.model_set();
        let binding = set.binding(name).expect("the role map fills the role");
        binding.invocation().thinking
    };
    assert_eq!(thinking(&ctx, "strong"), Some(true));
    assert_eq!(thinking(&ctx, "fast"), Some(false));
    assert_eq!(thinking(&review, "strong"), Some(true));
    assert_eq!(thinking(&review, "fast"), Some(false));
    assert_eq!(
        ctx.default_binding()
            .expect("the role map fills the role")
            .invocation()
            .thinking,
        None,
        "neither prompt declares a thinking switch for `default`"
    );
    assert_eq!(prelude_packs(&ctx), ["web"]);
    assert_eq!(
        prelude_packs(&review),
        ["kit", "web"],
        "each prompt's own Packs' preludes, in the order it declares them"
    );
    assert_eq!((section_count(&ctx), section_count(&review)), (1, 2));
    assert_eq!((loop_cap(&ctx), loop_cap(&review)), (24, 3));
    assert_eq!(ctx.refusal(), None, "the params lack nothing");
}

#[test]
fn a_prompt_fork_swaps_the_prompt_the_arguments_and_the_store_and_keeps_the_rest() {
    let ctx = test_state(&linking_prompt("", ""));
    let made_for = ChainId::root().child(3);
    let child = ctx
        .with_prompt("review.md", json!({ "topic": "tea" }), made_for.clone())
        .expect("the run holds the prompt its prompt links");
    assert!(Arc::ptr_eq(&ctx.shared, &child.shared));
    assert!(Arc::ptr_eq(ctx.turns(), child.turns()));
    assert!(Arc::ptr_eq(ctx.emitter(), child.emitter()));
    assert_eq!(**child.args(), json!({ "topic": "tea" }));
    assert_eq!(**ctx.args(), json!({}), "the fork leaves its source alone");
    assert_eq!(held(&ctx).made_for, ChainId::root());
    assert_eq!(held(&child).made_for, made_for);

    // A file in one store is no file of the other.
    let write = |ctx: &ChainState, path: &str| {
        fresh_store_view(&held(ctx).store, "the fork test's write")
            .and_then(|view| view.write(path, b"x"))
            .expect("a fresh view writes");
    };
    let exists = |ctx: &ChainState, path: &str| {
        fresh_store_view(&held(ctx).store, "the fork test's read")
            .and_then(|view| view.exists(path))
            .expect("a fresh view reads")
    };
    write(&ctx, "own.md");
    write(&child, "child.md");
    assert!(exists(&ctx, "own.md") && !exists(&ctx, "child.md"));
    assert!(exists(&child, "child.md") && !exists(&child, "own.md"));

    // The other forks keep the prompt and the store.
    let task: TaskId = "0.3.1".parse().expect("a task id parses");
    for fork in [child.with_args(json!("text")), child.with_task(task, None)] {
        assert_eq!(fork.prompt().file(), "review.md");
        assert!(std::ptr::eq(held(&fork), held(&child)));
    }

    // A fork back onto the run's own prompt gets a store of its own
    // too, and a name the run holds no prompt under gets nothing.
    let back = child
        .with_prompt("prompt", json!({}), made_for.child(0))
        .expect("the run holds its own prompt under its name");
    assert_eq!(back.prompt().file(), "prompt");
    assert!(Arc::ptr_eq(ctx.prompt(), back.prompt()));
    assert!(!exists(&back, "own.md"));
    assert!(
        ctx.with_prompt("absent.md", json!({}), made_for).is_none(),
        "the run holds no prompt under that name"
    );
}

#[test]
fn a_store_goes_when_the_last_state_that_shares_it_lets_go() {
    let ctx = test_state(&linking_prompt("", ""));
    let mut child = ctx
        .with_prompt("review.md", json!({}), ChainId::root().child(0))
        .expect("the run holds the prompt its prompt links");
    let mut sharer = child.with_args(json!({ "n": 1 }));
    let store = Arc::downgrade(child.store.as_ref().expect("the fork made a store"));

    sharer.release_ended();
    assert!(
        sharer.store().is_err(),
        "a state that let go holds no store"
    );
    assert!(
        store.upgrade().is_some(),
        "the state the store was made for still holds it"
    );
    child.release_ended();
    assert!(store.upgrade().is_none(), "the last holder let go");
    assert!(
        ctx.store().is_ok(),
        "the state the child forked from keeps its own store"
    );
}

#[test]
fn release_ended_drops_the_chains_strong_reference_to_its_args() {
    let ctx = test_state(&test_prompt());
    let mut child = ctx.with_args(json!({ "blob": "large" }));
    let weak = Arc::downgrade(child.args());
    child.release_ended();
    assert!(
        weak.upgrade().is_none(),
        "releasing args drops the only strong reference to the child's args"
    );
    assert_eq!(**child.args(), json!({}));
}

/// The file of the prompt `ctx`'s run holds under `name`.
fn prompt_named<'a>(ctx: &'a ChainState, name: &str) -> Option<&'a str> {
    ctx.prompt_named(name).map(|prompt| prompt.file())
}

#[test]
fn a_run_holds_its_own_prompt_and_each_prompt_it_links_under_their_names() {
    let ctx = test_state(&linking_prompt("", ""));
    assert_eq!(prompt_named(&ctx, "prompt"), Some("prompt"));
    assert_eq!(prompt_named(&ctx, "review.md"), Some("review.md"));
    assert_eq!(prompt_named(&ctx, "absent.md"), None);
}

#[test]
fn a_test_model_set_replaces_the_set_of_the_runs_own_prompt_alone() {
    let ctx = test_state(&linking_prompt("", "")).with_models_for_test(ModelBindings::default());
    assert!(ctx.model_set().bindings().is_empty());
    let back = ctx
        .with_prompt("prompt", json!({}), ChainId::root().child(0))
        .expect("the run holds its own prompt under its name");
    assert!(
        Arc::ptr_eq(ctx.model_set(), back.model_set()),
        "a fork onto the run's own prompt finds the replaced set"
    );
}

#[test]
fn a_task_fork_reports_into_the_shared_buffer_under_its_own_task() {
    let ctx = test_state(&test_prompt());
    let task: TaskId = "0.1".parse().expect("a task id parses");
    let arm = ctx.with_task(task.clone(), None);
    ctx.emitter().report(
        "Only",
        runvil_engine_types::event_lifecycle::SECTION_STARTED,
    );
    arm.emitter().report(
        "Only",
        runvil_engine_types::event_lifecycle::SECTION_STARTED,
    );
    // Both emitters share one buffer, drained through either context.
    let events = arm.take_events();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].provenance().task, TaskId::from(ChainId::root()));
    assert_eq!(events[1].provenance().task, task);
    assert_eq!(events[1].provenance().seq, 0);
}

#[test]
fn a_filled_role_binds_with_the_catalog_info_its_render_receives() {
    let prompt = test_prompt();
    let info =
        test_model_with("catalog-model", 65_536, ThinkingSupport::Switchable).with_provider("acme");
    let ctx = RunParams::new(TEST_SEED, runvil_types::Timestamp::UNIX_EPOCH)
        .with_roles(BTreeMap::from([(ModelRole::default_role(), info.clone())]));
    let state = state_over(&prompt, ctx);
    let set = state.model_set();
    let binding = set.binding("default").expect("the filled role binds");
    assert_eq!(binding.render_info(), info);
    assert_eq!(state.refusal(), None, "the prompt requires nothing");
}

#[test]
fn an_unavailable_roster_pack_records_no_vendor_and_a_pack_listed_twice_keeps_its_last_entry() {
    let web = PackId::parse("web").expect("a static valid Pack id");
    let usable = RosterEntry::Usable {
        vendor: "acme".to_owned(),
    };
    let down = RosterEntry::Unavailable {
        reason: "the server is down".to_owned(),
    };
    let state = state_over(
        &test_prompt(),
        RunParams::new(TEST_SEED, runvil_types::Timestamp::UNIX_EPOCH)
            .with_packs([(web.clone(), usable), (web.clone(), down.clone())]),
    );
    let tool = ToolId::parse("web/fetch").expect("a static valid tool id");
    assert_eq!(
        state.tool_set().vendor_for(&tool),
        None,
        "an unavailable Pack has no vendor"
    );
    assert_eq!(
        state.tool_set().roster_for_test().get(&web),
        Some(&down),
        "one roster entry per Pack, the last one given, carrying its reason"
    );
}
