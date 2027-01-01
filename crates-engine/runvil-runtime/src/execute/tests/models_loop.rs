//! Model loops return terminal text and preserve tool exchanges across rounds.
//! These fixtures are shared with the compaction, exit and tool tests.

use runvil_prompt::test_support::one_section;

use super::fixtures::echo_tool;
use super::*;
use crate::test_support::scenario::test_binding;

#[path = "models_loop-arguments.rs"]
mod arguments;

#[path = "models_loop-author-shapes.rs"]
mod author_shapes;

/// The model set a loop test's run uses: `default` (the role every section
/// starts on, model `test-model`) and `strong` (model `other-model`), so an
/// explicit handle provably runs on its own frozen binding.
pub(super) fn loop_models() -> ModelBindings {
    let mut set = ModelBindings::default();
    set.push(test_binding(
        "default",
        "A general model for tests",
        "test-model",
    ));
    set.push(test_binding("strong", "A second model", "other-model"));
    set
}

/// The name a tool call's origin gives a round on the loop model bound
/// under `alias`: the name part of the model's id, which also holds a
/// server namespace.
#[track_caller]
pub(super) fn loop_model_name(alias: &str) -> String {
    loop_models()
        .binding(alias)
        .expect("the loop models bind the alias")
        .id()
        .name()
        .to_owned()
}

/// A run of `source` whose model set is the loop models from its start.
pub(super) fn loop_scenario(source: impl Into<String>) -> Scenario {
    Scenario::new(source).models(loop_models())
}

/// The section body the cap, trust, scoping, exit-rule, and observation
/// tests run: one loop over a single user message, then the terminal
/// record's text.
pub(super) const LOOP_TO_TEXT: &str = "context:user('ask the model')\n\
     return models.loop()";

#[test]
fn models_loop_returns_terminal_text() {
    let scripted = ScriptedChat::new(vec![text("final answer")]);
    let source = one_section(
        "context:user('hello')
         local result = models.loop()
         assert(result == 'final answer')
         return 'ok'",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(trace.text(), "ok");
    assert_eq!(scripted.call_count(), 1, "one terminal turn is one request");
    let bodies = scripted.requests();
    assert_eq!(bodies[0].messages[0].role(), MessageRole::User);
    assert_eq!(bodies[0].messages[0].content(), "hello");
    assert!(
        bodies[0].tools.is_empty(),
        "no tools in scope means no tools on the wire: {bodies:?}"
    );
}

#[test]
fn models_loop_repeats_model_tool_rounds_and_appends_each_exchange() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("call_1", "echo", "{\"value\":\"one\"}")]),
        calls(&[("call_2", "echo", "{\"value\":\"two\"}")]),
        text("both done"),
    ]);
    let source = one_section(
        "tools.offer('tools/echo')
         context:user('echo twice')
         assert(models.loop() == 'both done')
         return 'ok'",
    );
    let trace = loop_scenario(source)
        .offer("echo", echo_tool())
        .chat(&scripted)
        .run();
    assert_eq!(trace.text(), "ok");
    let bodies = scripted.requests();
    assert_eq!(bodies.len(), 3, "two tool rounds plus the terminal round");
    let tool_turns: Vec<&str> = bodies[2]
        .messages
        .iter()
        .filter(|message| message.role() == MessageRole::Tool)
        .map(SharedItem::content)
        .collect();
    assert_eq!(
        tool_turns,
        ["echoed: one", "echoed: two"],
        "the terminal round's conversation includes both exchanges: {bodies:?}"
    );
}

#[test]
fn replayed_tool_calls_reach_the_chat_effect_as_typed_blocks() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("call_1", "echo", "{\"value\":\"one\"}")]),
        text("done"),
    ]);
    let source = one_section(
        "tools.offer('tools/echo')
         context:user('echo once')
         return models.loop()",
    );
    let trace = loop_scenario(source)
        .offer("echo", echo_tool())
        .chat(&scripted)
        .run();
    assert_eq!(trace.text(), "done");
    let bodies = scripted.requests();
    assert_eq!(bodies.len(), 2, "one tool round plus the terminal round");
    let messages = bodies[1].messages_json();
    assert_eq!(
        messages[1],
        json!({"role":"assistant", "blocks":[{
            "type":"tool_call", "id":"call_1", "name":"echo", "arguments":{"value":"one"}, "executor":"client"
        }]})
    );
    assert_eq!(
        messages[2],
        json!({"role":"tool", "blocks":[{
            "type":"tool_reply", "call_id":"call_1", "is_error":false,
            "content":[{"type":"text", "text":"echoed: one"}]
        }]})
    );
}

#[test]
fn models_loop_dispatches_adhoc_and_bound_tools() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("call_1", "grab", "{\"value\":\"x\"}")]),
        calls(&[("call_2", "echo", "{\"value\":\"y\"}")]),
        text("tools done"),
    ]);
    let source = one_section(
        "tools.offer('tools/echo')
         tools.offer(tools.adhoc({ name = 'grab', description = 'Local grab', parameters = { value = 'string' } }, function(args)
           return 'grabbed ' .. args.value
         end))
         context:user('use both tools')
         models.loop()
         return 'ok'",
    );
    let trace = loop_scenario(source)
        .offer("echo", echo_tool())
        .chat(&scripted)
        .run();
    assert_eq!(trace.text(), "ok");
    let bodies = scripted.requests();
    assert_eq!(
        bodies[0].tools.len(),
        2,
        "both the adhoc and the bound tool are advertised: {bodies:?}"
    );
}

#[test]
fn an_offer_after_the_first_loop_raises_and_the_second_loop_sends_the_same_empty_list() {
    let scripted = ScriptedChat::new(vec![text("no tools"), text("still none")]);
    let source = one_section(
        "context:user('first')
         models.loop()
         local ok, err = pcall(tools.offer, 'tools/echo')
         assert(not ok, 'the first loop fixed the empty list')
         context:user('second')
         assert(models.loop() == 'still none')
         return tostring(err)",
    );
    let trace = loop_scenario(source)
        .offer("echo", echo_tool())
        .chat(&scripted)
        .run();
    assert_eq!(
        trace.text(),
        refused(
            12,
            "tools.offer: the section's tool list is fixed at its first models.loop round; \
             make every offer before the first loop, or offer in another section"
        )
    );
    let bodies = scripted.requests();
    assert_eq!(bodies.len(), 2, "one tool-free round per loop");
    assert!(
        bodies.iter().all(|body| body.tools.is_empty()),
        "both loops send the empty list the first rendered: {bodies:?}"
    );
}

#[test]
fn a_handles_loop_runs_on_its_frozen_binding() {
    let scripted = ScriptedChat::new(vec![text("first"), text("second")]);
    let source = runvil_prompt::test_support::prompt(
        "models: { strong: {} }",
        &[(
            "Only",
            "local other = models.get('strong')
         context:user('one')
         local first = models.loop(other)
         context:user('two')
         return first .. '|' .. models.loop(other)",
        )],
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(trace.text(), "first|second");
    let bodies = scripted.requests();
    assert_eq!(bodies.len(), 2, "two loops, two requests");
    for body in &bodies {
        assert_eq!(
            body.model.name(),
            "other-model",
            "the handle's frozen binding serves, not the section default: {bodies:?}"
        );
    }
}

#[test]
fn adhoc_handlers_cannot_write_context_during_a_batch() {
    let scripted = ScriptedChat::new(vec![
        calls(&[
            ("c1", "grab", "{\"value\":\"a\"}"),
            ("c2", "grab", "{\"value\":\"b\"}"),
        ]),
        text("done"),
    ]);
    let source = one_section(
        "context:user('grab twice')
         local seen = {}
         tools.offer(tools.adhoc({ name = 'grab', description = 'Local grab', parameters = { value = 'string' } }, function(args)
           seen[#seen + 1] = not pcall(function() context:user('illegal') end)
           return 'grabbed ' .. args.value
         end))
         assert(models.loop() == 'done')
         assert(#seen == 2, 'both calls in the batch ran')
         assert(seen[1] and seen[2])
         return 'ok'",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(trace.text(), "ok");
    assert_eq!(
        scripted.requests()[1].tool_contents(),
        ["grabbed a", "grabbed b"]
    );
    assert_eq!(scripted.requests()[1].messages.len(), 4);
}
