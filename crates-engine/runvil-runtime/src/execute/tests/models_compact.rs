use runvil_prompt::test_support::one_section;

use super::models_loop::loop_scenario;
use super::*;

#[test]
fn a_short_history_goes_directly_to_chat() {
    let scripted = ScriptedChat::new(vec![text("answer")]);
    let source = one_section(
        "context:user('question')
return models.loop()",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(trace.text(), "answer");
    assert_eq!(scripted.call_count(), 1);
    assert_eq!(scripted.requests()[0].messages[0].content(), "question");
}
