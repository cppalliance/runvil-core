//! Section boundaries isolate context.
use runvil_prompt::test_support::PromptSource;

use super::models_loop::loop_scenario;
use super::*;
/// Runs `source` over the loop models against `replies`, returning what
/// the run returned beside the scripted model that served its rounds.
#[track_caller]
fn run(source: &PromptSource, replies: Vec<ScriptedReply>) -> (String, ScriptedChat) {
    let scripted = ScriptedChat::new(replies);
    let trace = loop_scenario(source.build()).chat(&scripted).run();
    (trace.text().to_owned(), scripted)
}

/// The user texts of every request the scripted model received, in order.
fn user_texts(scripted: &ScriptedChat) -> Vec<Vec<String>> {
    scripted
        .requests()
        .iter()
        .map(|body| {
            body.messages
                .iter()
                .filter(|message| message.role() == MessageRole::User)
                .map(|message| message.content().to_owned())
                .collect()
        })
        .collect()
}

#[test]
fn a_jump_target_a_task_a_fanout_arm_and_a_called_section_each_start_empty() {
    let entry = "context:user('{name}')
return models.loop()";
    let named = |name: &str| entry.replace("{name}", name);
    let source = PromptSource::new()
        .section(
            "Main",
            "context:user('main')
             local called = call('../Called')
             local _, _, task = tasks.join_any({ tasks.spawn('../Task') })
             local arms = tasks.fanout('Arm', { 'a', 'b' })
             var.seen = table.concat({called,task,arms[1].text,arms[2].text,models.loop()}, '|')
             jump('../Next')",
        )
        .section(
            "### Arm",
            "context:user(item)
return models.loop()",
        )
        .section(
            "Next",
            "context:user('next')
return var.seen .. '|' .. models.loop()",
        )
        .section("Called", &named("called"))
        .section("Task", &named("task"));
    let (out, scripted) = run(&source, (0..6).map(|_| text("ok")).collect());
    assert_eq!(out, "ok|ok|ok|ok|ok|ok");
    let mut sent = user_texts(&scripted);
    sent.sort();
    assert_eq!(
        sent,
        ["a", "b", "called", "main", "next", "task"].map(|v| vec![v.to_owned()])
    );
}

#[test]
fn a_called_sections_loop_sends_only_its_own_list_and_leaves_the_callers() {
    let source = PromptSource::new()
        .section(
            "Main",
            "context:user('caller')
             local called = call('../Called')
             return called .. '|' .. models.loop()",
        )
        .section(
            "Called",
            "context:user('callee')
             return models.loop()",
        );
    let (out, scripted) = run(&source, vec![text("callee reply"), text("caller reply")]);
    assert_eq!(out, "callee reply|caller reply");
    assert_eq!(
        user_texts(&scripted),
        [vec!["callee".to_owned()], vec!["caller".to_owned()]],
        "each round sends only its own section's list"
    );
}

#[test]
fn a_section_starts_empty_after_the_preamble_ran_a_loop() {
    let source = PromptSource::new()
        .preamble(
            "context:user('preamble question')
             var.preamble = models.loop()",
        )
        .section(
            "Only",
            "context:user('new')
return var.preamble .. '|' .. models.loop()",
        );
    let (out, scripted) = run(&source, vec![text("first"), text("second")]);
    assert_eq!(out, "first|second");
    assert_eq!(
        user_texts(&scripted),
        [vec!["preamble question"], vec!["new"]]
    );
}
#[test]
fn handler_writes_fail_until_the_loop_returns() {
    let source = PromptSource::new().section(
        "Only",
        "tools.offer(tools.adhoc({name='check',description='Check'}, function()
for _,role in ipairs({'system','user','assistant'}) do
assert(not pcall(function() context[role](context,'blocked') end))
end
return 'ok'
end))
context:user('first')
assert(models.loop() == 'done')
context:user('next')
return models.loop()",
    );
    let (out, scripted) = run(
        &source,
        vec![
            calls(&[("one", "check", "{}")]),
            text("done"),
            text("final"),
        ],
    );
    assert_eq!(out, "final");
    assert_eq!(
        user_texts(&scripted),
        [vec!["first"], vec!["first"], vec!["first", "next"]]
    );
}
