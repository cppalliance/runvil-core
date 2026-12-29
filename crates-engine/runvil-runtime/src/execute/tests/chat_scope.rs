//! Tests for the `Chat` arm's tool scope from a section VM: every round
//! sends the section's Static Set, its offered catalog tools and adhoc
//! tools as the first round froze them.

use runvil_prompt::test_support::one_section;

use super::fixtures::echo_tool;
use super::models_loop::loop_scenario;
use super::*;

#[test]
fn a_round_advertises_the_section_scope_with_adhoc_tools() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("call_1", "grab", "{\"value\":\"x\"}")]),
        text("done"),
    ]);
    let source = one_section(
        "tools.offer('tools/echo')
         tools.offer(tools.adhoc({ name = 'grab', description = 'Local grab', parameters = { value = 'string' } }, function(args)
           return 'grabbed ' .. args.value
         end))
         context:user('use the adhoc tool')
         models.loop()
         return 'ok'",
    );
    let trace = loop_scenario(source)
        .offer("echo", echo_tool())
        .chat(&scripted)
        .run();
    assert_eq!(trace.text(), "ok");
    let body = &scripted.requests()[0];
    assert_eq!(
        body.tool_names(),
        ["echo", "grab"],
        "the bound scope then the adhoc tools: {body:?}"
    );
}
