//! `models.compact(model?)`: one manual compaction of the section's
//! `messages` list outside any loop. It runs the built-in Rust compactor
//! on the section's current model or the given model handle, returns
//! `nil`, and refuses to start while a loop or a compaction runs.

use runvil_prompt::test_support::one_section;

use super::models_loop::loop_scenario;
use super::*;

/// The refusal of a compaction started while a loop or a compaction runs.
const COMPACT_RUNNING: &str =
    "models.compact cannot start while a loop or a compaction is already running in this section";

#[test]
fn models_compact_summarizes_older_turns_and_returns_nil() {
    let scripted = ScriptedChat::new(vec![text("condensed"), text("final")]);
    let source = one_section(
        "messages:system('be brief')
         messages:user('q1')
         messages:assistant('a1')
         messages:user('q2')
         messages:assistant('a2')
         messages:user('q3')
         local result = models.compact()
         models.loop()
         return table.concat({
           tostring(result), #messages, messages[2].content,
           tostring(messages[2].meta.summary), messages[#messages].content,
         }, '|')",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(
        trace.text(),
        "nil|6|Summary of the earlier conversation: condensed|true|final"
    );
    assert_eq!(
        scripted.call_count(),
        2,
        "the summary infer and the loop round"
    );
}

#[test]
fn models_compact_accepts_a_model_handle_and_is_a_noop_when_nothing_can_compact() {
    let scripted = ScriptedChat::new(vec![text("from strong")]);
    let source = one_section(
        "messages:user('q1')
         messages:assistant('a1')
         messages:user('q2')
         local noop = models.compact()
         local before = #messages
         messages:assistant('a2')
         messages:user('q3')
         local strong = models.get('strong')
         local done = models.compact(strong)
         return table.concat({
           tostring(noop), before, tostring(done), #messages, messages[1].content,
         }, '|')",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(
        trace.text(),
        "nil|3|nil|4|Summary of the earlier conversation: from strong"
    );
    assert_eq!(scripted.requested_models(), ["other-model"]);
}

#[test]
fn models_compact_refuses_while_a_loop_runs() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("c1", "probe", "{\"value\":\"x\"}")]),
        text("done"),
    ]);
    let source = one_section(
        "local seen
         tools.offer(tools.adhoc({ name = 'probe', description = 'Probe models.compact', parameters = { value = 'string' } }, function()
           local ok, err = pcall(models.compact)
           seen = tostring(ok) .. ':' .. err.kind .. ':' .. tostring(err)
           return 'probed'
         end))
         messages:user('go')
         models.loop()
         return seen .. '|' .. #messages",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(
        trace.text(),
        format!("false:lua:{}|4", refused(12, COMPACT_RUNNING))
    );
}

#[test]
fn models_compact_checks_its_arity_and_handle_type() {
    let scripted = ScriptedChat::new(vec![]);
    let source = one_section(
        "messages:user('kept')
         local strong = models.get('strong')
         local function refusal(...)
           local ok, err = pcall(models.compact, ...)
           return tostring(ok) .. ':' .. err.kind .. ':' .. tostring(err)
         end
         return table.concat({
           refusal('fast'),
           refusal(42),
           refusal(4.5),
           refusal(strong, 'extra'),
           #messages,
         }, '\\n')",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    let refusals = [
        "model must be a model handle, got string",
        "model must be a model handle, got integer",
        "model must be a model handle, got number",
        "models.compact takes () or (model)",
    ]
    .map(|message| format!("false:lua:{}", refused(13, message)));
    let lines: Vec<&str> = trace.text().lines().collect();
    assert_eq!(lines[..4], refusals);
    assert_eq!(lines[4], "1", "a refused call leaves the list alone");
}
