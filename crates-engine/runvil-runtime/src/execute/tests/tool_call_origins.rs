//! Tests for what a tool call's origin names beyond its section: the
//! section entry that made the call, the value that entry reads as
//! `sys.id`, and for a model call the model of the round that requested
//! it, which the section's message list recorded when the round was sent.
//! A script call names no model.

use runvil_engine_types::event::Event;
use runvil_prompt::test_support::{one_section, prompt};

use super::fixtures::echo_tool;
use super::models_loop::{loop_model_name, loop_models, loop_scenario};
use super::*;
use crate::test_support::drive;
use crate::test_support::rig::{Rig, RigTrace};
use crate::test_support::scenario::text_of;
/// Runs `source` over the loop models with `echo` in the catalog, its
/// model rounds answered by `replies` in order.
#[track_caller]
fn run_echo(source: &str, replies: Vec<ScriptedReply>) -> (RigTrace, ScriptedChat) {
    let scripted = ScriptedChat::new(replies);
    let rig = Rig::run(
        loop_scenario(source)
            .offer("echo", echo_tool())
            .chat(&scripted),
    );
    (rig, scripted)
}

/// Runs `source`, which makes no model round, with `echo` in the catalog.
#[track_caller]
fn run_scripted(source: &str) -> RigTrace {
    Rig::run(loop_scenario(source).offer("echo", echo_tool()))
}

/// The origin of every tool call the run issued, in issue order.
fn origins(rig: &RigTrace) -> Vec<ToolCallOrigin> {
    rig.issued()
        .iter()
        .filter_map(|record| match record {
            EffectRecord::ToolCall { origin, .. } => Some(origin.clone()),
            _ => None,
        })
        .collect()
}

/// The model each tool call's origin names, in issue order.
fn models(rig: &RigTrace) -> Vec<Option<String>> {
    origins(rig)
        .into_iter()
        .map(|origin| origin.model().map(str::to_owned))
        .collect()
}

/// The origin of a script call made by the entry `entry` of `section`.
fn script_call(section: &str, entry: &str) -> ToolCallOrigin {
    ToolCallOrigin::new(section, ToolCaller::Script).with_entry(entry)
}

/// A section that offers `echo` and an adhoc `grab` whose handler runs
/// `handler`, then loops once and returns the final record's text.
fn grab_then_loop(handler: &str) -> String {
    prompt(
        "models: { strong: {} }",
        &[(
            "Only",
            &format!(
                "tools.offer('tools/echo')\n\
                 tools.offer(tools.adhoc({{ name = 'grab', description = 'Grab a value', parameters = {{ value = 'string' }} }}, function()\n\
                   {handler}\n\
                 end))\n\
                 context:user('Use the tools.')\n\
                 return models.loop()"
            ),
        )],
    )
}

/// The batch a [`grab_then_loop`] section's first round requests: `grab`,
/// then `echo`.
fn grab_then_echo() -> ScriptedReply {
    calls(&[
        ("c1", "grab", r#"{"value":"a"}"#),
        ("c2", "echo", r#"{"value":"b"}"#),
    ])
}

#[test]
fn a_model_calls_origin_names_its_rounds_model_and_a_script_calls_names_none() {
    let source = one_section(
        "tools.offer('tools/echo')\n\
         context:user('hello')\n\
         models.loop()\n\
         return tools.call('tools/echo', { value = 'script' })",
    );
    let (rig, _) = run_echo(
        &source,
        vec![
            calls(&[("call_1", "echo", r#"{"value":"model"}"#)]),
            text("done"),
        ],
    );
    assert_eq!(rig.trace().text(), "echoed: script");
    let ids: Vec<_> = rig
        .trace()
        .events()
        .iter()
        .filter_map(|event| match event {
            Event::ToolResult { tool_call_id, .. } => Some(tool_call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(ids, ["call_1", ""], "only the model supplies a call id");
    assert_eq!(
        origins(&rig),
        vec![
            ToolCallOrigin::new("Only", ToolCaller::Model)
                .with_entry("0.0")
                .with_model(loop_model_name("default"))
                .unwrap(),
            script_call("Only", "0.0"),
        ],
        "the model call names its round's model, and the script call after that round names none"
    );
}

#[test]
fn a_section_that_switches_models_between_rounds_reports_each_rounds_model() {
    let source = prompt(
        "models: { strong: {} }",
        &[(
            "Only",
            "tools.offer('tools/echo')\n\
             context:user('first')\n\
             models.loop()\n\
             models.use('strong')\n\
             context:user('second')\n\
             return models.loop()",
        )],
    );
    let (rig, _) = run_echo(
        &source,
        vec![
            calls(&[("call_1", "echo", r#"{"value":"a"}"#)]),
            text("one"),
            calls(&[("call_2", "echo", r#"{"value":"b"}"#)]),
            text("two"),
        ],
    );
    assert_eq!(rig.trace().text(), "two");
    assert_eq!(
        models(&rig),
        vec![
            Some(loop_model_name("default")),
            Some(loop_model_name("strong"))
        ],
        "each call names the model of the round that requested it"
    );
}

#[test]
fn an_adhoc_handlers_infer_on_another_model_leaves_the_batchs_later_call_on_its_rounds_model() {
    let (rig, scripted) = run_echo(
        &grab_then_loop("return models.infer(models.get('strong'), 'aside')"),
        vec![grab_then_echo(), text("aside reply"), text("final answer")],
    );
    assert_eq!(rig.trace().text(), "final answer");
    assert_eq!(
        scripted.requested_models(),
        ["test-model", "other-model", "test-model"],
        "the handler's round goes to another model between the loop's rounds"
    );
    assert_eq!(
        models(&rig),
        vec![Some(loop_model_name("default"))],
        "the call after the handler names the batch round's model"
    );
}

#[test]
fn an_adhoc_handlers_model_switch_leaves_the_batch_and_loop_on_their_original_model() {
    let (rig, scripted) = run_echo(
        &grab_then_loop("models.use('strong')\nreturn 'switched'"),
        vec![grab_then_echo(), text("final answer")],
    );
    assert_eq!(rig.trace().text(), "final answer");
    assert_eq!(
        scripted.requested_models(),
        ["test-model", "test-model"],
        "the active loop keeps its original binding across rounds"
    );
    assert_eq!(
        models(&rig),
        vec![Some(loop_model_name("default"))],
        "the call after the handler names the batch round's model"
    );
}

#[test]
fn re_entering_a_section_gives_each_entrys_call_its_own_entry_id() {
    let source = prompt(
        "",
        &[
            (
                "Loop",
                "tools.call('tools/echo', { value = 'x' })\n\
                 if var.again then return 'done' end\n\
                 var.again = true",
            ),
            ("Back", "jump('../Loop')"),
        ],
    );
    let rig = run_scripted(&source);
    assert_eq!(rig.trace().text(), "done");
    assert_eq!(
        origins(&rig),
        vec![script_call("Loop", "0.0"), script_call("Loop", "0.2")],
        "both entries share the section's name, and each names its own entry"
    );
}

#[test]
fn two_fanout_arms_of_one_section_name_different_entries() {
    let source = prompt(
        "",
        &[
            (
                "Main",
                "local r = tasks.fanout('../Worker', { 'a', 'b' })\n\
                 return r[1].text .. '|' .. r[2].text",
            ),
            (
                "Worker",
                "return tools.call('tools/echo', { value = item })",
            ),
        ],
    );
    let rig = run_scripted(&source);
    assert_eq!(rig.trace().text(), "echoed: a|echoed: b");
    let mut seen = origins(&rig);
    seen.sort_by(|left, right| left.entry.cmp(&right.entry));
    assert_eq!(
        seen,
        vec![
            script_call("Worker", "0.0.0"),
            script_call("Worker", "0.1.0")
        ],
        "each arm is its own entry of the one section"
    );
}

#[test]
fn a_model_tool_call_effect_carries_its_rounds_model_info_and_a_script_call_carries_none() {
    let source = prompt(
        "models: { strong: {} }",
        &[(
            "Only",
            "tools.offer('tools/echo')\n\
             context:user('first')\n\
             models.loop()\n\
             models.use('strong')\n\
             context:user('second')\n\
             models.loop()\n\
             return tools.call('tools/echo', { value = 'script' })",
        )],
    );
    let run = loop_scenario(source).offer("echo", echo_tool()).into_run();
    let mut replies = vec![
        calls(&[("call_1", "echo", r#"{"value":"a"}"#)]),
        text("one"),
        calls(&[("call_2", "echo", r#"{"value":"b"}"#)]),
        text("two"),
    ]
    .into_iter();
    let mut seen_models = Vec::new();
    let (result, _) = drive(run, |_, effect| match effect {
        Effect::Render { offered, .. } => EffectAnswer::Render(offered.clone()),
        Effect::Chat { binding, .. } => EffectAnswer::Chat(
            replies
                .next()
                .expect("a reply for each round")
                .answer()
                .map(|reply| (Box::new(reply), Box::new(binding.render_info()))),
        ),
        Effect::ToolCall { model, args, .. } => {
            seen_models.push(model.clone());
            let value = args["value"].as_str().unwrap_or_default();
            EffectAnswer::ToolCall(Ok(ToolOutput::trusted(format!("echoed: {value}"))))
        }
        other => panic!("unexpected effect: {other:?}"),
    });
    assert_eq!(text_of(result), "echoed: script");
    let models = loop_models();
    let default_info = models
        .binding("default")
        .expect("default role exists")
        .render_info();
    let strong_info = models
        .binding("strong")
        .expect("strong role exists")
        .render_info();
    assert_eq!(
        seen_models,
        vec![Some(default_info), Some(strong_info), None]
    );
}

#[test]
fn two_clerks_keep_actual_dispatch_across_a_role_switch() {
    use crate::test_support::scenario::test_model;
    use runvil_types::{ModelCatalog, ModelSelection};
    let source = prompt(
        "models: { fast: { fallback: default } }",
        &[
            (
                "Main",
                "return table.concat(tasks.fanout(models.get('fast'), '../Clerk', {'a','b'}), ',')",
            ),
            (
                "Clerk",
                "tools.offer('tools/echo'); context:user(item); models.loop(); return sys.model",
            ),
        ],
    );
    let mut run = Scenario::new(source)
        .current_model(test_model("old"))
        .offer("echo", echo_tool())
        .limits(super::scheduler::ceiling(1))
        .into_rig();
    let mut turns = 0;
    let mut tools = Vec::new();
    loop {
        let effects = match run.step() {
            Step::Pending { effects, .. } => effects,
            Step::Done { result, .. } => {
                assert_eq!(result.unwrap(), "new,new");
                break;
            }
        };
        assert!(!effects.is_empty());
        for issued in effects {
            let answer = match issued.effect {
                Effect::Render { offered, .. } => EffectAnswer::Render(offered),
                Effect::Chat { binding, .. } => {
                    assert_eq!(binding.id().name(), if turns == 0 { "old" } else { "new" });
                    if turns == 0 {
                        let next = test_model("new");
                        let next_selection = ModelSelection {
                            selected_model: Some(next.id().clone()),
                            ..Default::default()
                        };
                        run.set_models(ModelCatalog::new([next]).unwrap(), next_selection)
                            .unwrap();
                    }
                    let reply = if turns % 2 == 0 {
                        calls(&[("id", "echo", r#"{"value":"hi"}"#)])
                    } else {
                        text("done")
                    };
                    turns += 1;
                    EffectAnswer::Chat(
                        reply
                            .answer()
                            .map(|reply| (Box::new(reply), Box::new(binding.render_info()))),
                    )
                }
                Effect::ToolCall { model, .. } => {
                    tools.push(model.unwrap().id().name().to_owned());
                    EffectAnswer::ToolCall(Ok(ToolOutput::trusted("done")))
                }
                other => panic!("unexpected effect {other:?}"),
            };
            run.resume(issued.id, answer);
        }
    }
    assert_eq!(tools, ["old", "new"]);
    assert_eq!(turns, 4);
}
