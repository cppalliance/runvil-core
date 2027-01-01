//! Start tests that reach engine-only items: the separate stores of two
//! runs over one handle, the caller's role map filling the model set, and
//! the run's first step refusing an unsatisfiable prompt with the
//! model-readable notice or running a satisfiable one. The rest of the
//! suite runs against the `runvil-engine` facade.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};

use runvil_context::InferenceResponse;
use runvil_engine_types::event::Event;
use runvil_prompt::Prompt;
use runvil_prompt::test_support::parse_ok;
use runvil_types::{
    ErrorCode, ModelBinding, ModelDescriptor, ModelId, ModelRole, SamplingTemperature,
    ThinkingSupport,
};
use runvil_vfs::VfsRef;

use crate::execute::context::ChainState;
use crate::execute::tests::context::test_params;
use crate::execute::{Effect, EffectAnswer, RunParams};
use crate::test_support::scenario::{Scenario, role};
use crate::test_support::scripted_chat::{ScriptedChat, text};

/// A prompt declaring no Packs at all.
const DECLARES_NOTHING: &str = concat!(
    "---\n",
    "name: declares-nothing\n",
    "description: d\n",
    "runvil: 0\n",
    "---\n\n",
    "## Only\n\n",
    "Done.\n",
);

#[test]
fn two_runs_over_one_handle_have_separate_stores() {
    // Each run writes `paper.md` and a file named after itself, then
    // lists its store. The two runs take their steps in turn over one
    // handle, so both are live while both write the one path: each run's
    // store is its own files under its own claims, so neither write
    // conflicts, and neither run lists the file the other wrote.
    let source = runvil_prompt::test_support::prompt(
        "",
        &[(
            "Only",
            "store.write('paper.md', 'from ' .. args.text)\n\
             store.write(args.text .. '.md', 'x')\n\
             return table.concat(store.glob('**'), ',') .. '|' .. store.read('paper.md')",
        )],
    );
    let vfs = VfsRef::default();
    let start = |text: &str| {
        Scenario::new(&source)
            .vfs(vfs.clone())
            .args(&format!(r#"{{"text":"{text}"}}"#))
            .start()
    };
    let (mut a, mut b) = (start("a"), start("b"));
    assert!(a.step(), "run a's first step writes `paper.md`");
    assert!(
        b.step(),
        "run b's first step writes `paper.md` while run a is live"
    );
    while a.step() | b.step() {}
    assert_eq!(a.finish().text(), "a.md,paper.md|from a");
    assert_eq!(b.finish().text(), "b.md,paper.md|from b");
}

/// The model `name` with the given context window and thinking capability.
fn model_named(name: &str, context: u32, thinking: ThinkingSupport) -> ModelDescriptor {
    ModelDescriptor::new(
        ModelId::new("test", name).expect("the id is valid"),
        "A model for the prepare tests",
        NonZeroU32::new(context).expect("the context window is non-zero"),
        thinking,
    )
}

/// The one current model the caller chose, with the given context window
/// and thinking capability.
fn current_model(context: u32, thinking: ThinkingSupport) -> ModelDescriptor {
    model_named("current", context, thinking)
}

/// The caller's role map holding `entries`.
fn role_map(
    entries: impl IntoIterator<Item = (ModelRole, ModelDescriptor)>,
) -> BTreeMap<ModelRole, ModelDescriptor> {
    entries.into_iter().collect()
}

/// A scenario over `source` run under the one current model `model`.
fn under_model(source: &str, model: ModelDescriptor) -> Scenario {
    Scenario::new(source).current_model(model)
}

/// The aliases of the bindings in `bindings`, in order.
fn aliases(bindings: &[ModelBinding]) -> Vec<&str> {
    bindings.iter().map(ModelBinding::alias).collect()
}

/// A scenario declaring `front` and one section that returns `lua`.
fn declaring(front: &str, lua: &str) -> Scenario {
    Scenario::declaring(front, lua)
}

/// The state a run of `prompt` builds over `params`, as `Run::new` builds
/// it.
fn state_of(prompt: &Prompt, params: RunParams) -> ChainState {
    ChainState::root(Arc::new(prompt.clone()), "{}", params)
}

/// The refusal notice of `scenario`'s run, after asserting that its first
/// step failed it as `RequirementsUnmet` with no run events and no
/// effects.
#[track_caller]
fn refusal(scenario: Scenario) -> String {
    let trace = scenario.run();
    let error = trace.error();
    assert_eq!(error.code, ErrorCode::RequirementsUnmet, "{error}");
    assert!(
        trace.events().is_empty(),
        "a refused run reports no run events: {:?}",
        trace.events()
    );
    assert!(trace.effects().is_empty(), "a refused run issues nothing");
    error.to_string()
}

#[test]
fn a_one_model_map_binds_default_and_declared_roles_with_fallback_default() {
    let model = model_named("only", 32_000, ThinkingSupport::Switchable);
    let state = state_of(
        &parse_ok(DECLARES_NOTHING),
        test_params().with_roles(role_map([(ModelRole::default_role(), model.clone())])),
    );
    assert_eq!(state.refusal(), None);
    let set = state.model_set();
    assert_eq!(
        aliases(set.bindings()),
        ["default"],
        "a prompt with no models block binds only default"
    );
    assert_eq!(set.bindings()[0].id(), model.id());

    let declared = parse_ok(&runvil_prompt::test_support::prompt(
        "models: { writer: { fallback: default }, editor: { fallback: default } }",
        &[("Only", "return 'x'")],
    ));
    let state = state_of(
        &declared,
        test_params().with_roles(role_map([(ModelRole::default_role(), model.clone())])),
    );
    assert_eq!(state.refusal(), None);
    let bindings = state.model_set().bindings();
    assert_eq!(aliases(bindings), ["editor", "writer", "default"]);
    for binding in bindings {
        assert_eq!(binding.id(), model.id(), "role {}", binding.alias());
    }
}

#[test]
fn a_map_with_a_strong_entry_gives_strong_that_model_and_fallback_roles_the_default() {
    let default = model_named("default-model", 32_000, ThinkingSupport::Switchable);
    let strong = model_named("strong-model", 200_000, ThinkingSupport::Always);
    let prompt = parse_ok(&runvil_prompt::test_support::prompt(
        "models: { strong: { fallback: default }, fast: { fallback: default } }",
        &[("Only", "return 'x'")],
    ));
    let state = state_of(
        &prompt,
        test_params().with_roles(role_map([
            (ModelRole::default_role(), default.clone()),
            (role("strong"), strong.clone()),
        ])),
    );
    assert_eq!(state.refusal(), None);
    for binding in state.model_set().bindings() {
        let expected = if binding.alias() == "strong" {
            &strong
        } else {
            &default
        };
        assert_eq!(binding.id(), expected.id(), "role {}", binding.alias());
        assert_eq!(
            binding.context(),
            expected.context(),
            "role {}",
            binding.alias()
        );
    }
}

#[test]
fn a_context_minimum_above_the_filling_models_refuses_the_run_naming_that_role() {
    let notice = refusal(
        declaring(
            "models: { strong: { min_context: 200000, fallback: default } }",
            "return 'x'",
        )
        .current_model(current_model(32_000, ThinkingSupport::Switchable)),
    );
    assert_eq!(
        notice,
        "the environment cannot satisfy this prompt:\n\
         - role 'strong': requires a context of at least 200000 tokens; \
         the model filling it provides 32000"
    );

    let unannotated = ModelDescriptor::new(
        ModelId::new("test", "stock").expect("a valid model id"),
        "An unannotated model",
        None,
        None,
    );
    let notice = refusal(
        declaring(
            "models: { strong: { min_context: 200000, fallback: default } }",
            "return 'x'",
        )
        .current_model(unannotated),
    );
    assert_eq!(
        notice,
        "the environment cannot satisfy this prompt:\n\
         - role 'strong': requires a context of at least 200000 tokens; \
         the model filling it provides none"
    );
}

#[test]
fn a_thinking_requirement_the_filling_model_fails_refuses_the_run_in_role_order() {
    let never = model_named("never", 32_000, ThinkingSupport::Never);
    let always = model_named("always", 32_000, ThinkingSupport::Always);
    let notice = refusal(
        declaring(
            "models: { strong: { thinking: true, fallback: default }, small: { thinking: false, fallback: default } }",
            "return 'x'",
        )
        .current_model(never)
        .role_model(role("small"), always),
    );
    assert_eq!(
        notice,
        "the environment cannot satisfy this prompt:\n\
         - role 'small': requires 'thinking: false'; \
         the thinking capability of the model filling it is Always\n\
         - role 'strong': requires 'thinking: true'; \
         the thinking capability of the model filling it is Never"
    );

    let unannotated = ModelDescriptor::new(
        ModelId::new("test", "stock").expect("a valid model id"),
        "An unannotated model",
        None,
        None,
    );
    let notice = refusal(
        declaring(
            "models: { strong: { thinking: true, fallback: default }, small: { thinking: false, fallback: default } }",
            "return 'x'",
        )
        .current_model(unannotated),
    );
    assert_eq!(
        notice,
        "the environment cannot satisfy this prompt:\n\
         - role 'small': requires 'thinking: false'; \
         the thinking capability of the model filling it is none\n\
         - role 'strong': requires 'thinking: true'; \
         the thinking capability of the model filling it is none"
    );
}

#[test]
fn a_role_binding_carries_the_description_of_the_model_that_fills_it() {
    let prompt = parse_ok(&runvil_prompt::test_support::prompt(
        "models: { strong: { fallback: default } }",
        &[("Only", "return 'x'")],
    ));
    let state = state_of(
        &prompt,
        test_params().with_roles(role_map([(
            ModelRole::default_role(),
            current_model(32_000, ThinkingSupport::Never),
        )])),
    );
    assert_eq!(state.refusal(), None);
    let set = state.model_set();
    let strong = set.binding("strong").expect("the strong role is bound");
    assert_eq!(strong.description(), "A model for the prepare tests");
    assert_eq!(set.bindings().len(), 2);
}

#[test]
fn thinking_true_on_strong_turns_thinking_on_for_strong_rounds_only() {
    let scripted = ScriptedChat::new(vec![text("a"), text("b")]);
    let trace = declaring(
        "models: { strong: { thinking: true, fallback: default }, fast: { fallback: default } }",
        "
        models.use('strong')
        local first = models.infer('one')
        models.use('fast')
        return first .. '|' .. models.infer('two')",
    )
    .current_model(model_named("model-a", 32_000, ThinkingSupport::Switchable))
    .chat(&scripted)
    .run();
    assert_eq!(trace.text(), "a|b");
    assert_eq!(trace.reply_turns(), [1, 2]);
    let thinking: Vec<_> = scripted
        .requests()
        .iter()
        .map(|body| body.options.thinking)
        .collect();
    assert_eq!(
        thinking,
        [Some(runvil_types::ThinkingRequest::Enabled), None],
        "the strong round asks for thinking and the fast round does not"
    );
}

#[test]
fn default_stays_unbound_when_only_strong_is_selected() {
    let strong = model_named("strong-model", 200_000, ThinkingSupport::Switchable);
    let prompt = parse_ok(&runvil_prompt::test_support::prompt(
        "models: { strong: {} }",
        &[("Only", "return 'x'")],
    ));
    let state = state_of(
        &prompt,
        test_params().with_roles(role_map([(role("strong"), strong.clone())])),
    );
    assert!(state.default_binding().is_none());
    assert_eq!(
        state.model_set().binding("strong").unwrap().id(),
        strong.id()
    );
    assert!(state.refusal().is_none());
}

#[test]
fn an_empty_map_leaves_the_model_set_empty_and_a_model_call_raises_model_required() {
    let state = state_of(
        &parse_ok(DECLARES_NOTHING),
        test_params().with_roles(BTreeMap::new()),
    );
    assert_eq!(state.refusal(), None);
    assert!(state.model_set().bindings().is_empty());

    let trace = declaring("", "return models.infer('ping')").run();
    let error = trace.error();
    assert_eq!(error.code, ErrorCode::ModelRequired, "{error}");
    assert_eq!(error.prose, ErrorCode::ModelRequired.prose());

    assert_eq!(
        declaring("", "return 'no model needed'").run().text(),
        "no model needed"
    );
}

#[test]
fn a_prompt_declaring_a_fallback_role_runs_on_default_and_can_pick_the_declared_role() {
    let scripted = ScriptedChat::new(vec![text("a"), text("b")]);
    let trace = declaring(
        "models: { strong: { fallback: default } }",
        "
        local first = models.infer('one')
        models.use('strong')
        return first .. '|' .. models.infer('two')",
    )
    .current_model(model_named("only", 32_000, ThinkingSupport::Switchable))
    .chat(&scripted)
    .run();
    assert_eq!(trace.text(), "a|b");
    assert_eq!(scripted.requested_models(), ["only", "only"]);
}

#[test]
fn a_use_of_each_role_runs_its_round_on_the_model_that_fills_the_role() {
    let scripted = ScriptedChat::new(vec![text("a"), text("b")]);
    let trace = declaring(
        "models: { strong: {}, fast: { fallback: default } }",
        "
        models.use('strong')
        local strong = models.infer('one')
        models.use('fast')
        return strong .. '|' .. models.infer('two')",
    )
    .current_model(model_named("model-a", 32_000, ThinkingSupport::Switchable))
    .role_model(
        role("strong"),
        model_named("model-b", 32_000, ThinkingSupport::Switchable),
    )
    .chat(&scripted)
    .run();
    assert_eq!(trace.text(), "a|b");
    assert_eq!(scripted.requested_models(), ["model-b", "model-a"]);
}

#[test]
fn a_strong_round_attributes_its_request_and_its_events_to_the_strong_model() {
    let requested = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorder = Arc::clone(&requested);
    let trace = declaring(
        "models: { strong: {} }",
        "
        models.use('strong')
        return models.infer('ping')",
    )
    .current_model(model_named("model-a", 32_000, ThinkingSupport::Switchable))
    .role_model(
        role("strong"),
        model_named("model-b", 32_000, ThinkingSupport::Switchable),
    )
    .chat_with(move |effect| {
        let Effect::Chat { binding, .. } = effect else {
            panic!("a model round, got {effect:?}");
        };
        let requested_name = binding.id().name().to_owned();
        recorder
            .lock()
            .expect("the recorder is not poisoned")
            .push(requested_name.clone());
        let completion =
            InferenceResponse::text(requested_name, "pong").expect("a text completion builds");
        EffectAnswer::Chat(Ok((Box::new(completion), Box::new(binding.render_info()))))
    })
    .run();
    assert_eq!(trace.text(), "pong");
    assert_eq!(
        *requested.lock().expect("the recorder is not poisoned"),
        ["model-b"]
    );
    let reply_models: Vec<&str> = trace
        .events()
        .iter()
        .filter_map(|event| match event {
            Event::AssistantReply { model, .. } => Some(model.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(reply_models, ["model-b"]);
}

/// A scenario over `lua`, with `default` on model A and `strong` on model B.
fn two_role_scenario(lua: &str) -> Scenario {
    declaring("models: { strong: {} }", lua)
        .current_model(model_named("model-a", 32_000, ThinkingSupport::Switchable))
        .role_model(
            role("strong"),
            model_named("model-b", 32_000, ThinkingSupport::Switchable),
        )
}

#[test]
fn a_saved_handle_puts_a_later_round_back_on_its_model() {
    let scripted = ScriptedChat::new(vec![text("a"), text("b")]);
    let trace = two_role_scenario(
        "
        local prev = models.current()
        models.use('strong')
        local first = models.infer('one')
        models.use(prev)
        return first .. '|' .. models.infer('two')",
    )
    .chat(&scripted)
    .run();
    assert_eq!(trace.text(), "a|b");
    assert_eq!(
        scripted.requested_models(),
        ["model-b", "model-a"],
        "the saved handle returns the section to the default model A"
    );
}

#[test]
fn models_use_of_a_handle_applies_its_options_on_top_of_the_handles_model() {
    let scripted = ScriptedChat::new(vec![text("a")]);
    let trace = two_role_scenario(
        "
        local prev = models.current()
        models.use(prev, { temperature = 0.2 })
        return models.infer('one')",
    )
    .chat(&scripted)
    .run();
    assert_eq!(trace.text(), "a");
    assert_eq!(scripted.requested_models(), ["model-a"]);
    assert_eq!(
        scripted.requests()[0]
            .options
            .temperature
            .map(SamplingTemperature::get),
        Some(0.2),
        "the temperature applies on top of the handle's own binding"
    );
}
#[path = "prepare-refusals.rs"]
mod refusals;
