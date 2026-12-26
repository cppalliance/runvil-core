//! The section's one `messages` list: every section entry gets a fresh,
//! empty list with its VM, which keeps its identity for the section's
//! whole life, is shared with the libraries the section requires, and
//! cannot be reassigned or written through. Outside a running loop or
//! compaction, Lua rewrites it with `replace`, `prune`, or `clear`. Both
//! loop entries run over it and take `()` or `(model)`. A record's `meta`
//! stays in the list and reaches tools, but never the model.

use runvil_prompt::test_support::PromptSource;

use super::models_loop::loop_scenario;
use super::*;

/// The refusal of an assignment of the `messages` global.
const GLOBAL_REFUSAL: &str = "messages is the section's conversation and cannot be reassigned; \
                              add records with append(record), or rewrite history with \
                              replace, prune, or clear";

/// The refusal of an assignment by index.
const INDEX_REFUSAL: &str = "messages cannot be assigned to by index; add records with \
                             append(record), or rewrite history with \
                             replace, prune, or clear";

/// The refusal of a write to a record view.
const VIEW_REFUSAL: &str = "records read from messages are read-only; rewrite history with \
                            replace, prune, or clear";

/// The refusal of `replace`, `prune`, or `clear` while a loop runs.
const EDIT_RUNNING_REFUSAL: &str =
    "cannot edit messages while a loop or compaction is running in this section";

/// The refusal of a loop started while another runs in the section.
const LOOP_RUNNING: &str = "a loop or a compaction is already running in this section; \
                            ask a side question with models.infer(prompt)";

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
fn a_section_reads_one_list_that_starts_empty_and_lua_reaches_no_other() {
    let source = PromptSource::new().prose(
        "Only",
        "```lua
         kept = messages
         first_len = #messages
         messages:user('one')
         ```

         ```lua
         local ok, err = pcall(function() return messages['new']() end)
         local own = tostring(err):find('attempt to call a nil value', 1, true) ~= nil
         return table.concat({
           tostring(kept == messages), first_len, #messages, tostring(messages['new']),
           tostring(ok), tostring(own),
         }, '|')
         ```",
    );
    let (out, scripted) = run(&source, vec![]);
    assert_eq!(scripted.call_count(), 0, "no round runs");
    assert_eq!(out, "true|0|1|nil|false|true");
}

#[test]
fn a_jump_target_a_task_a_fanout_arm_and_a_called_section_each_start_empty() {
    let entry = "local entry = #messages\n\
                 messages:user('{name}')\n\
                 return '{name}:' .. entry .. ':' .. #messages";
    let named = |name: &str| entry.replace("{name}", name);
    let source = PromptSource::new()
        .section(
            "Main",
            "messages:user('main')
             local called = call('../Called')
             local _, _, task = tasks.join_any({ tasks.spawn('../Task') })
             local arms = tasks.fanout('Arm', { 'a', 'b' })
             var.seen = table.concat({
               called, task, arms[1].text, arms[2].text, #messages .. ':' .. messages[1].content,
             }, '|')
             jump('../Next')",
        )
        .section(
            "### Arm",
            "local entry = #messages
             messages:user(item)
             return item .. ':' .. entry .. ':' .. #messages",
        )
        .section("Next", "return var.seen .. '|next:' .. #messages")
        .section("Called", &named("called"))
        .section("Task", &named("task"));
    let (out, scripted) = run(&source, vec![]);
    assert_eq!(scripted.call_count(), 0, "no round runs");
    assert_eq!(out, "called:0:1|task:0:1|a:0:1|b:0:1|1:main|next:0");
}

#[test]
fn a_called_sections_loop_sends_only_its_own_list_and_leaves_the_callers() {
    let source = PromptSource::new()
        .section(
            "Main",
            "messages:user('caller')
             local called = call('../Called')
             models.loop()
             return called .. '|' .. #messages .. '|' .. messages[#messages].content",
        )
        .section(
            "Called",
            "messages:user('callee')
             models.loop()
             return messages[#messages].content",
        );
    let (out, scripted) = run(&source, vec![text("callee reply"), text("caller reply")]);
    assert_eq!(out, "callee reply|2|caller reply");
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
            "messages:user('preamble question')
             models.loop()
             var.preamble = #messages",
        )
        .section("Only", "return var.preamble .. '|' .. #messages");
    let (out, scripted) = run(&source, vec![text("preamble reply")]);
    assert_eq!(out, "2|0");
    assert_eq!(
        scripted.call_count(),
        1,
        "only the preamble's loop sent a round"
    );
}

#[test]
fn a_required_library_reads_and_extends_the_requiring_sections_list() {
    let source = PromptSource::new()
        .section(
            "Main",
            "messages:user('main')
             local seen = require '/lib'
             return seen .. '|' .. #messages .. '|' .. messages[2].content",
        )
        .section(
            "lib",
            "local seen = #messages .. ':' .. messages[1].content
             messages:user('lib')
             return seen",
        );
    let (out, scripted) = run(&source, vec![]);
    assert_eq!(scripted.call_count(), 0, "no round runs");
    assert_eq!(out, "1:main|2|lib");
}

#[test]
fn assigning_the_global_by_index_or_through_a_view_raises_its_own_refusal() {
    let source = PromptSource::new().section(
        "Only",
        "messages:user('kept')
         local out = {}
         for _, write in ipairs({
           function() messages = {} end,
           function() messages[1] = { role = 'user', content = 'x' } end,
           function() messages[2] = { role = 'user', content = 'x' } end,
           function() messages[1].content = 'x' end,
         }) do
           local ok, err = pcall(write)
           out[#out + 1] = tostring(ok) .. ':' .. err.kind .. ':' .. tostring(err)
         end
         out[#out + 1] = #messages .. ':' .. messages[1].content
         return table.concat(out, '\\n')",
    );
    let (out, scripted) = run(&source, vec![]);
    assert_eq!(scripted.call_count(), 0, "no round runs");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 5, "{out}");
    let refusals = [GLOBAL_REFUSAL, INDEX_REFUSAL, INDEX_REFUSAL, VIEW_REFUSAL];
    for (line, refusal) in lines.iter().zip(refusals) {
        assert!(
            line.starts_with("false:lua:") && line.contains(refusal),
            "expected the lua-kind refusal {refusal:?}, got {line:?}"
        );
    }
    assert_eq!(
        lines[4], "1:kept",
        "the list still reads after the refusals"
    );
}

#[test]
fn replace_prune_and_clear_raise_inside_a_running_loops_handler_and_work_before_and_after() {
    let source = PromptSource::new().section(
        "Only",
        "local out = {}
         local function try(edit)
           local ok, err = pcall(edit)
           out[#out + 1] = tostring(ok) .. ':' .. err.kind .. ':' .. tostring(err)
         end
         tools.offer(tools.adhoc({ name = 'probe', description = 'Probe edits', parameters = { value = 'string' } }, function()
           try(function() messages:replace(1, 1) end)
           try(function() messages:prune() end)
           try(function() messages:clear() end)
           return 'probed'
         end))
         messages:user('drop', { compact = 'discard' }):user('kept')
         messages:prune()
         out[#out + 1] = #messages .. ':' .. messages[1].content
         models.loop()
         messages:replace(#messages, #messages)
         out[#out + 1] = #messages
         messages:clear()
         out[#out + 1] = #messages
         return table.concat(out, '\\n')",
    );
    let (out, scripted) = run(
        &source,
        vec![
            calls(&[("c1", "probe", "{\"value\":\"x\"}")]),
            text("reply"),
        ],
    );
    assert_eq!(
        scripted.call_count(),
        2,
        "the tool round and final reply run"
    );
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 6, "{out}");
    assert_eq!(lines[0], "1:kept");
    for line in &lines[1..4] {
        assert!(
            line.starts_with("false:lua:") && line.contains(EDIT_RUNNING_REFUSAL),
            "expected the lua-kind refusal {EDIT_RUNNING_REFUSAL:?}, got {line:?}"
        );
    }
    assert_eq!(lines[4], "3");
    assert_eq!(lines[5], "0");
}

#[test]
fn replace_prune_and_clear_work_between_loops_and_models_compact_summarizes() {
    let source = PromptSource::new().section(
        "Only",
        "messages:user(string.rep('x', 100000), { compact = 'discard' })
         messages:user('short')
         models.loop()
         local out = { #messages .. ':' .. messages[1].content }
         messages:clear()
         messages:user('fresh')
         models.loop()
         out[#out + 1] = #messages .. ':' .. messages[1].content
         messages:replace(#messages, #messages)
         out[#out + 1] = #messages .. ':' .. messages[1].content
         messages:clear()
         out[#out + 1] = #messages
         return table.concat(out, '|')",
    );
    let (out, scripted) = run(&source, vec![text("a1"), text("a2")]);
    assert_eq!(out, "2:short|2:fresh|1:fresh|0");
    assert_eq!(
        user_texts(&scripted),
        [vec!["short".to_owned()], vec!["fresh".to_owned()]],
        "each round sends the list as edited"
    );
}

#[test]
fn meta_reaches_a_tool_through_a_view_but_never_the_model() {
    let source = PromptSource::new().section(
        "Only",
        "tools.offer(tools.adhoc({ name = 'probe', description = 'Read a record' }, function(args)
           return args.record.meta.hint
         end))
         messages:system('be terse', { hint = 'system' })
           :user('look', { hint = 'user' })
           :assistant('', { { id = 'call_1', name = 'probe' } }, { hint = 'assistant' })
           :tool('probed', 'call_1', { hint = 'tool' })
           :append({ role = 'user', content = 'go on', meta = { hint = 'append' } })
         local probed = tools.call('adhoc/probe', { record = messages[5] })
         models.loop()
         local last = messages[#messages]
         return table.concat({ probed, #messages, last.content, tostring(last.meta) }, '|')",
    );
    let (out, scripted) = run(&source, vec![text("done")]);
    assert_eq!(
        out, "append|6|done|nil",
        "the tool reads the view's meta, and the loop's record holds none"
    );
    let requests = scripted.requests();
    assert_eq!(requests.len(), 1, "one round runs");
    let sent = requests[0].messages_json();
    assert_eq!(sent.as_array().map(Vec::len), Some(5), "{sent}");
    let wire = sent.to_string();
    assert!(
        !wire.contains("meta") && !wire.contains("hint"),
        "no meta reaches the model: {wire}"
    );
}

#[test]
fn the_loop_entry_takes_its_two_shapes_and_checks_its_arguments_before_a_running_loop() {
    let source = PromptSource::new().section(
        "Only",
        "local other = models.get('strong')
         local refusals = {}
         local function refuse(call)
           local ok, err = pcall(call)
           refusals[#refusals + 1] = tostring(ok) .. ':' .. err.kind .. ':' .. tostring(err)
         end
         tools.offer(tools.adhoc({ name = 'probe', description = 'Probe the loop entry', parameters = { value = 'string' } }, function()
           refuse(function() return models.loop(nil, nil) end)
           refuse(function() return models.loop(other, nil) end)
           refuse(function() return models.loop(42) end)
           refuse(function() return models.loop() end)
           refuse(function() return models.loop(other) end)
           return 'probed'
         end))
         messages:user('probe the entry')
         models.loop()
         return table.concat(refusals, '\\n') .. '\\n' .. #messages",
    );
    let (out, scripted) = run(
        &source,
        vec![calls(&[("c1", "probe", "{\"value\":\"x\"}")]), text("done")],
    );
    let arity = "models.loop takes () or (model)";
    let handle = "model must be a model handle, got integer";
    let expected = [arity, arity, handle, LOOP_RUNNING, LOOP_RUNNING]
        .map(|message| format!("false:lua:{}", refused(13, message)));
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines[..5],
        expected,
        "each function tail-calls the loop, so every refusal lands on the `pcall` line"
    );
    assert_eq!(
        lines[5], "4",
        "the user message, the call, its result, and the reply"
    );
    assert_eq!(scripted.call_count(), 2, "no refused entry sends a round");
}
