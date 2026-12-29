//! Invalid context appends leave the next request intact.
use super::*;
#[test]
fn rejected_appends_are_atomic() {
    let scripted = ScriptedChat::new(vec![text("done")]);
    let trace = Scenario::one(
        "context:user('kept')
assert(not pcall(function() context:system('late') end))
assert(not pcall(function() context:user('extra', {}) end))
assert(not pcall(function() context:assistant('extra', nil) end))
return models.loop()",
    )
    .bound()
    .chat(&scripted)
    .run();
    assert_eq!(trace.text(), "done");
    let requests = scripted.requests();
    assert_eq!(requests[0].messages.len(), 1);
    assert_eq!(requests[0].messages[0].content(), "kept");
}
