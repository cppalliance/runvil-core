//! The yield shims installed on a scheduler-mode section VM produce
//! well-formed protocol requests: `models.infer`, `call`, `tasks.fanout`, and
//! `tools.call` in their id and tool-object forms, the adhoc tool
//! handshake, the loop's batch and its requesting turn, `models.infer` with a
//! leading model handle, and a model handle's fields and lack of methods.

use runvil_context::InferenceResponse;
use runvil_lua::{
    AdhocToolOutcome, Answer, ChatOutcome, ChatResult, Request, ToolCallOutcome, YieldParse,
};
use runvil_types::{ModelBindings, ToolCall, ToolReply};
use runvil_vfs::{VfsOp, VfsOutcome};
use serde_json::json;

use super::{
    parse_request, resume_with, scheduler_vm, scheduler_vm_with_tools, start, test_models,
    test_tools, yielded_request,
};

#[test]
fn models_infer_yields_a_well_formed_request() {
    let vm = scheduler_vm(&ModelBindings::default(), None);
    match yielded_request(&vm, r#"return models.infer("summarize this")"#) {
        Request::Infer { prompt, binding } => {
            assert_eq!(prompt, "summarize this");
            assert_eq!(binding, None);
        }
        other => panic!("expected an infer request, got {other:?}"),
    }
}

#[test]
fn call_yields_target_args_and_the_var_snapshot() {
    let var = json!({ "k": 1 });
    let vm = scheduler_vm(&ModelBindings::default(), Some(&var));
    match yielded_request(&vm, r#"return call("../Child", { query = "papers" })"#) {
        Request::Call {
            target,
            args,
            var,
            from,
        } => {
            assert_eq!(target, "../Child");
            assert_eq!(args, Some(json!({ "query": "papers" })));
            assert_eq!(*var, json!({ "k": 1 }));
            assert_eq!(from, None, "a section's own call names no library");
        }
        other => panic!("expected a call request, got {other:?}"),
    }
}

#[test]
fn call_yields_a_string_as_given_the_args_table_as_its_data_and_no_args_as_none() {
    // The VM's `args` is the empty object, so `call(target, args)` yields
    // that object, read through the read-only table.
    let vm = scheduler_vm(&ModelBindings::default(), None);
    for (source, expected) in [
        (
            r#"return call("../Child", "plain text")"#,
            Some(json!("plain text")),
        ),
        (r#"return call("../Child", args)"#, Some(json!({}))),
        (r#"return call("../Child", {})"#, Some(json!({}))),
        (r#"return call("../Child")"#, None),
    ] {
        match yielded_request(&vm, source) {
            Request::Call { args, .. } => assert_eq!(args, expected, "{source}"),
            other => panic!("expected a call request, got {other:?}"),
        }
    }
}

#[test]
fn fanout_yields_a_spawn_per_member_starting_with_the_first() {
    // The fanout shim is Lua over the task protocol: its first yield is the
    // `spawn` of the first member, including the worker as the target, the
    // member as the `item` seed, its 1-based position as `index`, and the
    // caller's `var` snapshot.
    let vm = scheduler_vm(&ModelBindings::default(), None);
    match yielded_request(&vm, r#"return tasks.fanout("Worker", {"a", "b"})"#) {
        Request::Spawn {
            target,
            args,
            item,
            index,
            var,
            from,
        } => {
            assert_eq!(target, "Worker");
            assert_eq!(args, None, "an arm reads its caller's args");
            assert_eq!(item, Some(json!("a")));
            assert_eq!(index, Some(1));
            assert_eq!(*var, json!({}));
            assert_eq!(from, None, "a section's own fanout names no library");
        }
        other => panic!("expected a spawn request, got {other:?}"),
    }
}

#[test]
fn fanout_spawns_share_one_var_snapshot_allocation() {
    let initial = json!({ "k": 1, "nested": [10, 20] });
    let vm = scheduler_vm(&ModelBindings::default(), Some(&initial));
    let (thread, first_yield) = start(&vm, r#"return tasks.fanout("Worker", {"a", "b"})"#);
    let Request::Spawn { var: first_var, .. } = parse_request(&vm, first_yield) else {
        panic!("expected first spawn request");
    };
    let task_id: runvil_engine_types::ids::TaskId = "0.0".parse().expect("valid task id");
    let second_yield = resume_with(&vm, &thread, Answer::Spawn(task_id));
    let Request::Spawn {
        var: second_var, ..
    } = parse_request(&vm, second_yield)
    else {
        panic!("expected second spawn request");
    };
    assert_eq!(*first_var, initial);
    assert!(
        std::sync::Arc::ptr_eq(&first_var, &second_var),
        "all fanout arms must share the same Arc<Value> var snapshot"
    );
}

#[test]
fn fanout_rejects_an_empty_collection_before_any_spawn() {
    // The empty-collection guard runs in the shim before the first spawn
    // yield, so the call fails at the call site with the fixed message and
    // the driver never sees a request.
    let vm = scheduler_vm(&ModelBindings::default(), None);
    let (kind, message): (String, String) = vm
        .lua()
        .load(
            "local ok, err = pcall(tasks.fanout, 'Worker', {})\n\
             assert(not ok, 'an empty collection must fail')\n\
             return err.kind, tostring(err)",
        )
        .call(())
        .expect("the rejection is a pcall-able error table");
    assert_eq!(kind, "lua");
    assert_eq!(
        message,
        "tasks.fanout over an empty collection: no work is likely a bug"
    );
}

#[test]
fn tasks_spawn_yields_the_target_seeds_and_var() {
    let var = json!({ "k": 1 });
    let vm = scheduler_vm(&ModelBindings::default(), Some(&var));
    let source = r#"return tasks.spawn("../Child", { args = { query = "in" }, item = { name = "a" }, index = 2 })"#;
    match yielded_request(&vm, source) {
        Request::Spawn {
            target,
            args,
            item,
            index,
            var,
            from,
        } => {
            assert_eq!(target, "../Child");
            assert_eq!(args, Some(json!({ "query": "in" })));
            assert_eq!(item, Some(json!({ "name": "a" })));
            assert_eq!(index, Some(2));
            assert_eq!(*var, json!({ "k": 1 }));
            assert_eq!(from, None, "a section's own spawn names no library");
        }
        other => panic!("expected a spawn request, got {other:?}"),
    }
}

#[test]
fn tasks_spawn_resumes_with_a_methodless_task_table() {
    // The shim wraps the resumed id in `{ task = id }`: a plain table with
    // no metatable and no methods, so a handle stored in `var` survives
    // the serde boundary unchanged.
    let vm = scheduler_vm(&ModelBindings::default(), None);
    let (thread, _yielded) = start(
        &vm,
        "local t = tasks.spawn('../Child')\n\
         return t.task, getmetatable(t) == nil, next(t, 'task') == nil",
    );
    let (id, methodless, single_field): (String, bool, bool) = thread
        .resume((true, "0.3"))
        .expect("the shim returns the task table");
    assert_eq!(id, "0.3");
    assert!(methodless, "the task table is a plain table");
    assert!(single_field, "the task table holds exactly one field");
}

#[test]
fn tasks_spawn_rejects_non_table_options_at_the_call_site() {
    let vm = scheduler_vm(&ModelBindings::default(), None);
    let (kind, message): (String, String) = vm
        .lua()
        .load(
            "local ok, err = pcall(tasks.spawn, '../Child', 5)\n\
             assert(not ok, 'a non-table opts argument must fail')\n\
             return err.kind, tostring(err)",
        )
        .call(())
        .expect("the rejection is a pcall-able error table");
    assert_eq!(kind, "lua");
    assert_eq!(message, "tasks.spawn opts must be a table, got integer");
}

#[test]
fn tools_call_yields_a_well_formed_request() {
    // The tools.call shim installs in section VMs through the same setup
    // path as the other suspending calls; its yield parses into the
    // protocol's ToolCall variant with the author's args as JSON.
    let vm = scheduler_vm(&ModelBindings::default(), None);
    match yielded_request(&vm, r#"return tools.call("tools/echo", { value = "hi" })"#) {
        Request::ToolCall { alias, args, model } => {
            assert_eq!(alias, "tools/echo");
            assert_eq!(args, json!({ "value": "hi" }));
            assert_eq!(
                model, None,
                "a script call leaves the call id and turn unset"
            );
        }
        other => panic!("expected a tool_call request, got {other:?}"),
    }
}

#[test]
fn an_adhoc_tool_handler_runs_inside_the_block_coroutine() {
    // The two-yield handshake end to end: the `tool_call` yield, the
    // `Adhoc` answer handing over the handler, the handler's own `store`
    // yield from inside the same coroutine, the `adhoc_tool_done` yield
    // carrying its return, and the block's return with the answered text.
    // `jump` is refused while the handler runs and back afterward.
    let vm = scheduler_vm(&ModelBindings::default(), None);
    let (thread, yielded) = start(
        &vm,
        "local withheld\n\
         tools.offer(tools.adhoc({ name = 'grab', description = 'Grab a value', parameters = { value = 'string' } }, function(args)\n\
           local ok, err = pcall(jump, '../Other')\n\
           withheld = not ok\n\
             and tostring(err):find('jump is unavailable inside an adhoc tool handler', 1, true) ~= nil\n\
           store.write('grab.txt', args.value)\n\
           return 'stored ' .. args.value\n\
         end))\n\
         local out = tools.call('adhoc/grab', { value = 'hi' })\n\
         return out .. '|' .. tostring(withheld) .. '|' .. tostring(jump ~= nil)",
    );
    match parse_request(&vm, yielded) {
        Request::ToolCall { alias, model, .. } => {
            assert_eq!(alias, "adhoc/grab");
            assert_eq!(model, None);
        }
        other => panic!("the block's first yield is the tool call, got {other:?}"),
    }
    let yielded = resume_with(
        &vm,
        &thread,
        Answer::ToolCallResult(ToolCallOutcome::Adhoc {
            alias: "grab".to_owned(),
            args: json!({ "value": "hi" }),
            stop: false,
        }),
    );
    match parse_request(&vm, yielded) {
        Request::Store {
            op: VfsOp::Write { path, contents },
        } => {
            assert_eq!(path, "grab.txt");
            assert_eq!(contents, b"hi");
        }
        other => panic!("the handler's store call yields from the block, got {other:?}"),
    }
    let yielded = resume_with(&vm, &thread, Answer::Store(VfsOutcome::Unit));
    match parse_request(&vm, yielded) {
        Request::AdhocToolDone {
            outcome: AdhocToolOutcome::Returned(text),
        } => assert_eq!(text, "stored hi"),
        other => panic!("the handler's return is reported, got {other:?}"),
    }
    let returned = resume_with(
        &vm,
        &thread,
        Answer::ToolCallResult(ToolCallOutcome::Plain("stored hi".to_owned())),
    );
    let text: String = vm
        .lua()
        .unpack(
            returned
                .into_iter()
                .next()
                .expect("the block returns a value"),
        )
        .expect("the block returns a string");
    assert_eq!(text, "stored hi|true|true");
}

#[test]
fn the_loops_tool_call_yields_carry_the_turn_of_the_requesting_round() {
    // A round requesting two calls under turn 7: one `tool_calls` yield
    // carries both calls and that turn, so each call reports the round
    // that requested it however far the counter moved in between.
    let vm = scheduler_vm_with_tools(&test_models(), &test_tools(), None);
    let (thread, yielded) = start(&vm, "context:user('hi')\nreturn models.loop()");
    assert!(matches!(parse_request(&vm, yielded), Request::Chat { .. }));
    let call = |id: &str| {
        ToolCall::from_parts(id, "tools_echo", json!({ "value": id })).expect("valid call")
    };
    let round = ChatResult {
        outcome: ChatOutcome::Reply(Box::new(
            InferenceResponse::tool_calls("model", vec![call("c1"), call("c2")])
                .expect("valid batch"),
        )),
        finish_reason: Some("tool_calls".to_owned()),
        turn: 7,
        binding: None,
    };
    let yielded = resume_with(&vm, &thread, Answer::Chat(Box::new(round)));
    match parse_request(&vm, yielded) {
        Request::ToolCalls { calls, turn } => {
            let ids: Vec<&str> = calls.iter().map(|call| call.id.as_str()).collect();
            let args: Vec<serde_json::Value> =
                calls.iter().map(|call| call.arguments.clone()).collect();
            assert_eq!(ids, ["c1", "c2"]);
            assert_eq!(args, [json!({ "value": "c1" }), json!({ "value": "c2" })]);
            assert_eq!(turn, 7, "the batch carries the requesting round's turn");
        }
        other => panic!("the loop yields the round's calls, got {other:?}"),
    }
    let yielded = resume_with(
        &vm,
        &thread,
        Answer::ToolCallsResult(vec![
            ToolReply::text(&call("c1"), "echoed"),
            ToolReply::text(&call("c2"), "echoed"),
        ]),
    );
    assert!(matches!(parse_request(&vm, yielded), Request::Chat { .. }));
}

#[test]
fn tools_call_accepts_a_tool_object_in_place_of_the_id() {
    // A tool object stands for its canonical id; passing it as the leading
    // argument dispatches the tool it names.
    let vm = scheduler_vm_with_tools(&ModelBindings::default(), &test_tools(), None);
    match yielded_request(
        &vm,
        r#"return tools.call(tools.get("tools/echo"), { value = "hi" })"#,
    ) {
        Request::ToolCall { alias, args, .. } => {
            assert_eq!(alias, "tools/echo");
            assert_eq!(args, json!({ "value": "hi" }));
        }
        other => panic!("expected a tool_call request, got {other:?}"),
    }
}

#[test]
fn tools_call_rejects_a_first_argument_that_is_neither_a_string_nor_a_tool() {
    // The polymorphism is a tool id or a tool object; anything else is the
    // call's own error at the protocol boundary, so an author pcall
    // catches it at the call site.
    let vm = scheduler_vm(&ModelBindings::default(), None);
    let (_thread, yielded) = start(&vm, "return tools.call(42, {})");
    let value = yielded.into_iter().next().expect("one yielded value");
    match Request::from_yield(vm.lua(), &value) {
        YieldParse::Refused(error) => {
            let message = format!("{error:?}");
            assert!(
                message.contains("tools.call takes a tool id or a tool object, got integer"),
                "the rejection names the expected forms: {message}"
            );
        }
        other => panic!("expected the call's own error, got {other:?}"),
    }
}

#[test]
fn a_leading_handle_infer_runs_on_its_frozen_binding() {
    let vm = scheduler_vm(&test_models(), None);
    let request = yielded_request(
        &vm,
        r#"
            local h = models.get("fast")
            local u = models.use("fast")
            assert(h.name == "fast" and h.model_id == "test-model")
            assert(u.name == "fast")
            return models.infer(h, "yo")
            "#,
    );
    match request {
        Request::Infer {
            prompt,
            binding: Some(binding),
        } => {
            assert_eq!(prompt, "yo");
            assert_eq!(binding.alias(), "fast");
            assert_eq!(binding.id().name(), "test-model");
        }
        other => panic!("expected an infer request with a binding, got {other:?}"),
    }
}

#[test]
fn a_handle_from_models_get_infers_without_a_proxy() {
    let vm = scheduler_vm(&test_models(), None);
    match yielded_request(&vm, r#"return models.infer(models.get("fast"), "yo")"#) {
        Request::Infer {
            prompt,
            binding: Some(binding),
        } => {
            assert_eq!(prompt, "yo");
            assert_eq!(binding.alias(), "fast");
        }
        other => panic!("expected an infer request with a binding, got {other:?}"),
    }
}

#[test]
fn model_handles_expose_their_fields_and_no_methods() {
    // A model handle is a frozen, inspectable userdata: every documented
    // field reads, and a callable name it does not have raises.
    let models = test_models();
    let vm = scheduler_vm(&models, None);
    let program = super::compile_block(
        r##"
            local h = models.get("fast")
            local ok = pcall(function() return h.nothing end)
            local inferred = pcall(function() return h.infer end)
            local looped = pcall(function() return h.loop end)
            return tostring(type(h) == "userdata") .. "#" ..
              type(h.name) .. "|" .. type(h.label) .. "|" .. type(h.model_id)
                .. "|" .. type(h.description) .. "|" .. type(h.context)
                .. "|" .. type(h.provider) .. "|" .. tostring(h.thinking)
                .. "|" .. tostring(h.temperature) .. "|" .. tostring(h.max_tokens)
                .. "#" .. tostring(not ok and not inferred and not looped)
            "##,
    );
    let runvil_lua::CoroStep::Done(runvil_lua::LuaBlockResult::Returned(Some(got))) =
        super::run_models_block(&vm, &models, &program).expect("the handle probe evaluates")
    else {
        panic!("expected handle probe return");
    };
    assert_eq!(
        got,
        "true#string|string|string|string|number|nil|nil|nil|nil#true"
    );
}
