//! The cross-record structural rules `messages:replace` enforces at the
//! call site: system messages leading the list, paired tool-call batches,
//! unique tool-call IDs, and plain-text composed system blocks. Any
//! violation raises at `replace` and leaves `messages` unchanged.

use runvil_prompt::test_support::one_section;

use super::*;

/// A section with a system block, a user turn, one answered tool-call
/// batch, and a second user record, running `body` under `pcall`.
fn section_with(body: &str) -> String {
    one_section(&format!(
        "messages:system('be brief')
         messages:user('q1')
         messages:assistant('', {{ {{ id = 'c1', name = 'echo', arguments = {{ value = 'v' }} }} }})
         messages:tool('r1', 'c1')
         messages:user('q2')
         local ok, err = pcall(function()
           {body}
         end)
         assert(not ok, 'the invalid edit is refused')
         return table.concat({{ err.kind, tostring(err), #messages, messages[5].content }}, '|')"
    ))
}

#[test]
fn each_broken_structural_rule_raises_at_replace_and_leaves_messages_unchanged() {
    let lua = |line: u32, what: &str| format!("lua|{}", refused(line, what));
    let cases = [
        (
            "an unanswered batch",
            "messages:replace(5, 5, { role = 'assistant', content = '', tool_calls = { \
             { id = 'c2', name = 'echo', arguments = { value = 'v' } } } })",
            lua(16, "messages[5] tool call \"c2\" has no tool result"),
        ),
        (
            "a split batch",
            "messages:replace(4, 3, { role = 'user', content = 'between' })",
            lua(16, "messages[3] tool call \"c1\" has no tool result"),
        ),
        (
            "a duplicate call id",
            "messages:replace(5, 5, { role = 'assistant', content = '', tool_calls = { \
             { id = 'c1', name = 'echo', arguments = { value = 'v' } } } }, \
             { role = 'tool', content = 'r2', tool_call_id = 'c1' })",
            lua(
                16,
                "messages[5] tool call id \"c1\" duplicates an earlier tool call",
            ),
        ),
        (
            "an orphan tool record",
            "messages:replace(3, 3)",
            lua(
                16,
                "messages[3] is an orphan tool record: no pending assistant tool call with id \
                 \"c1\"",
            ),
        ),
        (
            "a late system record",
            "messages:replace(5, 5, { role = 'system', content = 'late' })",
            lua(
                16,
                "messages[5] is a system message after a non-system message; system messages \
                 lead the list, and only replace can change the leading block",
            ),
        ),
        (
            "a non-text composed system block",
            "messages:replace(1, 0, { role = 'system', content = { { type = 'text', text = 'rules' } } })",
            lua(
                16,
                "messages[1] is a system message with content parts; only plain text system \
                 messages can be composed",
            ),
        ),
    ];
    for (rule, body, refusal) in cases {
        let scripted = ScriptedChat::new(vec![]);
        let trace = loop_scenario(section_with(body)).chat(&scripted).run();
        assert_eq!(
            trace.text(),
            format!("{refusal}|5|q2"),
            "{rule} raises its error and leaves the records"
        );
        assert_eq!(scripted.call_count(), 0, "{rule}: no request leaves");
    }
}
