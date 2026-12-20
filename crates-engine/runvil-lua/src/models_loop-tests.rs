//! Tests for the `models.loop` adapter over a fresh VM: Lua's type names,
//! both entries' argument checks, the envelope failure, the chat answer's
//! userdata, and each step's action.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use mlua::{Function, Lua, MultiValue, Value};
use runvil_engine_types::error::{Error, ErrorCode, ErrorFact};
use runvil_engine_types::metrics::ToolCallEvent;
use runvil_engine_types::tools::ToolId;
use runvil_types::{ModelBinding, ModelId, ModelInvocation, make_completion_error};
use serde_json::json;

use super::{
    LOOP_RUNNING, LoopControl, Machine, Phase, STOP_OUTSIDE_LOOP, Then, act, compact_begin,
    engine_type_name, envelope_failure, loop_begin, stop_function,
};
use crate::compactors::OverflowReason;
use crate::error_value::{ErrorKind, error_kind, error_table, retained_error};
use crate::hardening::CancelHook;
use crate::messages::MessageList;
use crate::models::LuaModelHandle;
use crate::protocol::{AdhocToolOutcome, Answer, ChatOutcome, ChatResult, Request, YieldParse};
use crate::test_support::answer_envelope;
use crate::tests::refused;

#[path = "models_loop/machine-tests.rs"]
mod machine;

/// A requested call named `echo`, its arguments naming its id.
pub(super) fn echo_call(id: &str) -> ToolCallEvent {
    ToolCallEvent::new(id, "echo", json!({ "id": id }))
}

/// A served round with no product, under turn 7.
pub(super) fn round() -> ChatResult {
    ChatResult {
        outcome: ChatOutcome::Empty(None),
        finish_reason: None,
        turn: 7,
    }
}

/// A model handle's userdata over a stub binding.
fn handle(lua: &Lua) -> Value {
    let binding = ModelBinding::new(
        "fast",
        "a test model",
        ModelId::gateway("m1").expect("a static model id is valid"),
        ModelInvocation::new(),
        std::num::NonZeroU32::MIN,
    );
    Value::UserData(
        lua.create_userdata(LuaModelHandle::from_binding(binding))
            .unwrap(),
    )
}

#[test]
fn lua_type_name_is_luas_type_with_an_integer_named_integer() {
    let lua = Lua::new();
    let lua_type: Function = lua.load("return type").eval().unwrap();
    let values = [
        Value::Nil,
        Value::Boolean(true),
        Value::Integer(1),
        Value::Number(1.5),
        Value::String(lua.create_string("s").unwrap()),
        Value::Table(lua.create_table().unwrap()),
        Value::Function(lua_type.clone()),
        Value::Thread(lua.create_thread(lua_type.clone()).unwrap()),
        handle(&lua),
        Value::NULL,
        Value::Error(Box::new(mlua::Error::runtime("boom"))),
    ];
    for value in values {
        let expected = match value {
            Value::Integer(_) => "integer".to_owned(),
            _ => lua_type.call::<String>(value.clone()).unwrap(),
        };
        assert_eq!(engine_type_name(&value), expected, "{value:?}");
    }
}

/// Installs the `_G` guard on `lua` and an empty list in its `messages`
/// slot, as a section VM's injection does, and returns that list.
fn install_section_list(lua: &Lua) -> MessageList {
    crate::globals::install(lua).unwrap();
    let list = MessageList::default();
    crate::messages::install_messages(lua, &list).unwrap();
    list
}

/// `loop_begin` over a new flag and control on `lua`, capped at `max_rounds`.
/// The guard and the section's list must already be installed.
fn begin_with_flag(lua: &Lua, max_rounds: usize) -> (Function, Arc<AtomicBool>, Arc<LoopControl>) {
    let running = Arc::new(AtomicBool::new(false));
    let control = Arc::new(LoopControl::default());
    let selection = Arc::new(Mutex::new(None));
    let hook = CancelHook::default();
    let begin = loop_begin(lua, max_rounds, &selection, &running, &control, &hook).unwrap();
    (begin, running, control)
}

#[test]
fn the_entry_checks_its_arguments_in_order_with_the_shims_texts() {
    let lua = Lua::new();
    install_section_list(&lua);
    let (begin, running, _) = begin_with_flag(&lua, 2);
    let selection = Arc::new(Mutex::new(None));
    let compact = compact_begin(&lua, &selection, &running).unwrap();
    let outcomes: Vec<String> = lua
        .load(
            "local begin, compact, h, null = ...
             local function probe(entry, ...)
               local _ <close>, step, tag, value = entry(...)
               if step then step(false, 'ended') end
               return type(step) .. '|' .. tag .. '|' .. tostring(value and value.op or value)
             end
             return {
               probe(begin, h, nil), probe(begin, 5, nil), probe(begin, 5), probe(begin, null),
               probe(begin), probe(begin, nil), probe(begin, h),
               probe(compact, h, nil), probe(compact, 5), probe(compact, null),
               probe(compact), probe(compact, nil), probe(compact, h),
             }",
        )
        .call((begin, compact, handle(&lua), Value::NULL))
        .unwrap();
    let raise = |message: &str| format!("nil|raise|{}", refused(message));
    let loop_arity = raise("models.loop takes () or (model)");
    let compact_arity = raise("models.compact takes () or (model)");
    let integer = raise("model must be a model handle, got integer");
    let userdata = raise("model must be a model handle, got userdata");
    let started = "function|yield|chat".to_owned();
    let noop = "nil|return|nil".to_owned();
    assert_eq!(
        outcomes,
        [
            loop_arity.clone(),
            loop_arity,
            integer.clone(),
            userdata.clone(),
            started.clone(),
            started.clone(),
            started,
            compact_arity,
            integer,
            userdata,
            noop.clone(),
            noop.clone(),
            noop,
        ]
    );
}

#[test]
fn every_started_loop_yields_the_sections_one_list() {
    let lua = Lua::new();
    let list = install_section_list(&lua);
    let (begin, _, _) = begin_with_flag(&lua, 2);
    lua.load("messages:user('u')").exec().unwrap();
    let (sent, served): (Value, Value) = lua
        .load(
            "local begin, h = ...
             local function messages_sent(...)
               local _ <close>, step, _, request = begin(...)
               step(false, 'ended')
               return request.messages
             end
             return messages_sent(), messages_sent(h)",
        )
        .call((begin, handle(&lua)))
        .unwrap();
    let global: Value = lua.globals().get("messages").unwrap();
    assert_eq!(sent, global);
    assert_eq!(served, global);
    assert_eq!(list.to_records(), vec![crate::tests::user("u")]);
}

#[test]
fn a_running_loop_refuses_another_until_its_step_ends_or_fails() {
    let lua = Lua::new();
    install_section_list(&lua);
    let (begin, running, control) = begin_with_flag(&lua, 2);
    let selection = Arc::new(Mutex::new(None));
    let capped = loop_begin(
        &lua,
        0,
        &selection,
        &running,
        &control,
        &CancelHook::default(),
    )
    .unwrap();
    let flag = Arc::clone(&running);
    let is_running = lua
        .create_function(move |_, ()| Ok(flag.load(Ordering::Relaxed)))
        .unwrap();
    let seen: String = lua
        .load(
            "local begin, capped, running, h = ...
             local seen = {}
             local function note(label) seen[#seen + 1] = label .. '=' .. tostring(running()) end
             local function refusal(...)
               local _ <close>, refused, tag, err = begin(...)
               return type(refused) .. '|' .. tag .. '|' .. tostring(err)
             end
             note('idle')
             local _guard1, step = begin()
             note('started')
             note('loop ' .. refusal())
             note('handle ' .. refusal(h))
             note(step(false, 'ended'))
             local _, _, exhausted = capped()
             note('capped ' .. exhausted)
             local _guard2, failing = begin()
             note('restarted')
             note(tostring(pcall(failing, 'not a round')))
             return table.concat(seen, ',')",
        )
        .call((begin, capped, is_running, handle(&lua)))
        .unwrap();
    let refused = format!("nil|raise|{}=true", refused(LOOP_RUNNING));
    assert_eq!(
        seen,
        format!(
            "idle=false,started=true,loop {refused},handle {refused},raise=false,\
             capped raise=false,restarted=true,false=false"
        )
    );
}

#[test]
fn a_step_failing_on_a_full_heap_after_an_overflow_leaves_no_flag_set() {
    let lua = Lua::new();
    let _list = install_section_list(&lua);
    lua.load(
        "messages:user('a prompt long enough to summarize')\
         :assistant('a1')\
         :user('q2')\
         :assistant('a2')\
         :user('q3')",
    )
    .exec()
    .unwrap();
    let (begin, running, control) = begin_with_flag(&lua, 2);
    let mut judged = false;
    for headroom in (0..64 * 1024).step_by(8) {
        let (_guard, step, _, _): (Value, Function, Value, Value) = begin.call(()).unwrap();
        let overflowed = ChatResult {
            outcome: ChatOutcome::Overflow(OverflowReason::Precheck),
            ..round()
        };
        let (envelope, _) = answer_envelope(&lua, Ok(Answer::Chat(Box::new(overflowed)))).unwrap();
        lua.gc_collect().unwrap();
        lua.set_memory_limit(lua.used_memory() + headroom).unwrap();
        let stepped = step.call::<MultiValue>(envelope);
        lua.set_memory_limit(0).unwrap();
        let failed = stepped.is_err() && !running.load(Ordering::Relaxed) && !control.is_active();
        let returned = step.call::<MultiValue>((true, "summary")).is_ok();
        judged |= failed && returned;
        assert!(!running.load(Ordering::Relaxed));
        assert!(!control.is_active());
        if stepped.is_ok() {
            break;
        }
    }
    assert!(
        judged,
        "no headroom failed the step after it judged the overflow"
    );
}

#[test]
fn models_stop_is_refused_during_models_compact_and_available_only_during_models_loop() {
    let lua = Lua::new();
    let _list = install_section_list(&lua);
    lua.load(
        "messages:user('a prompt long enough to summarize')\
         :assistant('a1')\
         :user('q2')\
         :assistant('a2')\
         :user('q3')",
    )
    .exec()
    .unwrap();
    let (begin, running, control) = begin_with_flag(&lua, 2);
    let selection = Arc::new(Mutex::new(None));
    let compact = compact_begin(&lua, &selection, &running).unwrap();
    let stop = stop_function(&lua, &control).unwrap();
    let results: Vec<String> = lua
        .load(
            "local begin, compact, stop = ...
             local function call_stop(...)
               local ok, value = pcall(stop, ...)
               return tostring(ok) .. '|' .. tostring(value)
             end
             local out = {}
             out[#out + 1] = call_stop()
             do
               local _ <close>, cstep, ctag = compact()
               assert(ctag == 'yield', 'compact suspends on infer')
               out[#out + 1] = call_stop()
               cstep(true, 'short summary')
             end
             do
               local _ <close>, lstep, ltag = begin()
               assert(ltag == 'yield', 'loop suspends on chat')
               out[#out + 1] = call_stop()
               out[#out + 1] = call_stop()
               out[#out + 1] = call_stop(1)
               lstep(false, 'ended')
             end
             out[#out + 1] = call_stop()
             return out",
        )
        .call((begin, compact, stop))
        .unwrap();
    assert_eq!(results.len(), 6);
    assert!(results[0].starts_with("false|") && results[0].contains(STOP_OUTSIDE_LOOP));
    assert!(
        results[1].starts_with("false|") && results[1].contains(STOP_OUTSIDE_LOOP),
        "models.stop must raise while models.compact holds loop_running: {}",
        results[1]
    );
    assert_eq!(results[2], "true|nil");
    assert_eq!(results[3], "true|nil");
    assert!(
        results[4].starts_with("false|")
            && results[4].contains("models.stop takes no arguments, got integer"),
        "{}",
        results[4]
    );
    assert!(results[5].starts_with("false|") && results[5].contains(STOP_OUTSIDE_LOOP));
}

#[test]
fn envelope_failure_keeps_an_error_table_and_wraps_anything_else() {
    let lua = Lua::new();
    let table = error_table(&lua, &Error::canceled()).unwrap();
    let kept = envelope_failure(&lua, Value::Table(table.clone())).unwrap();
    assert_eq!(kept.to_pointer(), table.to_pointer());
    let boom = Value::String(lua.create_string("boom").unwrap());
    let wrapped = envelope_failure(&lua, boom).unwrap();
    let raised = retained_error(&lua, &wrapped)
        .unwrap()
        .expect("an error table");
    assert_eq!(
        (error_kind(&raised), raised.code, raised.message.as_str()),
        (ErrorKind::Lua, ErrorCode::LuaRuntime, "boom")
    );
}

#[test]
fn a_chat_answer_resumes_as_a_chat_result_userdata_the_step_takes_whole() {
    let lua = Lua::new();
    let served = ChatResult {
        outcome: ChatOutcome::ToolCalls(vec![
            echo_call("c1").with_tool(Some(ToolId::parse("web/fetch").unwrap())),
        ]),
        finish_reason: Some("tool_calls".to_owned()),
        ..round()
    };
    let (envelope, retained) = answer_envelope(&lua, Ok(Answer::Chat(Box::new(served)))).unwrap();
    assert!(retained.is_none());
    let values = envelope.into_vec();
    let Some(Value::UserData(resumed)) = values.get(1).cloned() else {
        panic!("the chat answer resumes as a userdata, got {values:?}");
    };
    assert!(resumed.is::<ChatResult>());
    let values = MultiValue::from_vec(values);
    let (mut machine, _) = Machine::begin(
        2,
        MessageList::default(),
        Value::Nil,
        None,
        false,
        CancelHook::default(),
        Arc::new(LoopControl::default()),
    );
    let then = machine.step_values(&lua, values).unwrap();
    assert!(matches!(then, Then::ToolCalls { .. }));
    assert!(
        resumed.borrow::<ChatResult>().is_err(),
        "the step takes the result out of the userdata"
    );
}

#[test]
fn an_arrivals_answer_reads_as_its_messages_in_a_round_and_in_the_final_check() {
    let lua = Lua::new();
    for checking in [false, true] {
        let texts = vec!["first".to_owned(), "second".to_owned()];
        let (envelope, _) = answer_envelope(&lua, Ok(Answer::Arrivals(texts))).unwrap();
        let list = MessageList::default();
        let (mut machine, _) = Machine::begin(
            2,
            list.clone(),
            Value::Nil,
            None,
            false,
            CancelHook::default(),
            Arc::new(LoopControl::default()),
        );
        if checking {
            machine.phase = Phase::Checking;
        }
        let then = machine.step_values(&lua, envelope).unwrap();
        assert!(matches!(then, Then::Chat { .. }));
        assert_eq!(list.to_records().len(), 2);
    }
    let (failed, _) = answer_envelope(&lua, Err(Error::canceled())).unwrap();
    let (mut machine, _) = Machine::begin(
        2,
        MessageList::default(),
        Value::Nil,
        None,
        false,
        CancelHook::default(),
        Arc::new(LoopControl::default()),
    );
    machine.phase = Phase::Checking;
    let refusal = machine
        .step_values(&lua, failed)
        .expect_err("a failed answer to the final check holds no messages");
    assert!(
        refusal.to_string().contains("the loop's inbox read failed"),
        "the final check takes only its messages: {refusal}"
    );
}

/// `act`'s tag and values for `then`.
fn action(lua: &Lua, then: Then<Value>) -> (String, Vec<Value>) {
    let mut values = act(lua, then).unwrap().into_vec().into_iter();
    let tag: String = lua
        .unpack(values.next().expect("act returns its tag first"))
        .unwrap();
    (tag, values.collect())
}

/// The request `act` yields for `then`, as the protocol parses it.
fn parsed(lua: &Lua, then: Then<Value>) -> Request {
    let (tag, values) = action(lua, then);
    assert_eq!((tag.as_str(), values.len()), ("yield", 1));
    match Request::from_yield(lua, &values[0]) {
        YieldParse::Request(request) => request,
        other => panic!("the yield parses, got {other:?}"),
    }
}

#[test]
fn act_yields_each_request_as_the_protocol_parses_it() {
    let lua = Lua::new();
    let tool_call = Then::ToolCall {
        call: Box::new(echo_call("c1")),
        turn: 7,
    };
    let Request::ToolCall { alias, args, model } = parsed(&lua, tool_call) else {
        panic!("a tool_call request");
    };
    let model = model.expect("the loop's call is model-issued");
    assert_eq!(
        (alias.as_str(), model.call_id.as_str(), model.turn),
        ("echo", "c1", 7)
    );
    assert_eq!(args, json!({ "id": "c1" }));
    let returned = Value::String(lua.create_string("text").unwrap());
    let outcome = |then| match parsed(&lua, then) {
        Request::AdhocToolDone { outcome } => outcome,
        other => panic!("an adhoc_tool_done request, got {other:?}"),
    };
    let done = outcome(Then::Report(Some(returned)));
    assert!(matches!(done, AdhocToolOutcome::Returned(text) if text == "text"));
    assert!(matches!(
        outcome(Then::Report(None)),
        AdhocToolOutcome::Raised
    ));
    let arrivals = parsed(&lua, Then::Arrivals);
    assert!(matches!(arrivals, Request::Arrivals), "got {arrivals:?}");
    let infer = parsed(
        &lua,
        Then::Infer {
            prompt: "Summarize".to_owned(),
            handle: None,
        },
    );
    assert!(
        matches!(infer, Request::Infer { ref prompt, binding: None } if prompt == "Summarize"),
        "got {infer:?}"
    );
    let list = Value::UserData(lua.create_userdata(MessageList::default()).unwrap());
    let receiver = handle(&lua);
    for (handle, expected) in [(Some(receiver.clone()), receiver), (None, Value::Nil)] {
        let messages = list.clone();
        let (tag, values) = action(&lua, Then::Chat { messages, handle });
        let Value::Table(chat) = &values[0] else {
            panic!("a request table");
        };
        assert_eq!(tag, "yield");
        assert_eq!(chat.raw_get::<String>("op").unwrap(), "chat");
        assert_eq!(chat.raw_get::<Value>("messages").unwrap(), list);
        assert_eq!(chat.raw_get::<Value>("handle").unwrap(), expected);
    }
}

#[test]
fn act_names_each_call_return_and_raise_with_its_values() {
    let lua = Lua::new();
    let value = |text: &str| Value::String(lua.create_string(text).unwrap());
    let tagged = |tag: &str, values: Vec<Value>| (tag.to_owned(), values);
    let handler = Then::Handle {
        handler: value("h"),
        args: value("a"),
    };
    assert_eq!(
        action(&lua, handler),
        tagged("handler", vec![value("h"), value("a")])
    );
    assert_eq!(action(&lua, Then::Return), tagged("return", Vec::new()));
    assert_eq!(
        action(&lua, Then::Raise(value("x"))),
        tagged("raise", vec![value("x")])
    );
    let mut new = make_completion_error(ErrorCode::EmptyReply, "empty");
    new.facts.insert(ErrorFact::FinishReason, "stop".into());
    let raised = [
        (
            Then::RaiseNew(crate::make_context_exhausted_error("precheck")),
            "context_exhausted",
            "precheck",
        ),
        (Then::RaiseNew(new), "empty_model_reply", "stop"),
    ];
    for (then, kind, field) in raised {
        let (tag, values) = action(&lua, then);
        let Value::Table(table) = &values[0] else {
            panic!("an error table");
        };
        let read = |name| table.raw_get::<String>(name).unwrap();
        let (field_name, code) = if kind == "context_exhausted" {
            ("reason", ErrorCode::ContextExhausted)
        } else {
            ("finish_reason", ErrorCode::EmptyReply)
        };
        assert_eq!((tag.as_str(), read("kind").as_str()), ("raise", kind));
        assert_eq!(read("code"), code.tag());
        assert_eq!(read(field_name), field);
    }
}

#[test]
fn model_tool_call_args_preserve_u64_above_i64_max_and_non_object_values() {
    let lua = Lua::new();
    let big: u64 = 9_223_372_036_854_775_809;
    let big_call = ToolCallEvent::new("c_big", "echo", json!({ "big": big }));
    let Request::ToolCall { args, .. } = parsed(
        &lua,
        Then::ToolCall {
            call: Box::new(big_call.clone()),
            turn: 1,
        },
    ) else {
        panic!("expected ToolCall");
    };
    assert_eq!(
        args["big"].as_u64(),
        Some(big),
        "u64 above i64::MAX must survive the trampoline without float rounding: {args}"
    );

    let non_object_call = ToolCallEvent::new("c_arr", "echo", json!([1, 2]));
    let Request::ToolCalls { calls, .. } = parsed(
        &lua,
        Then::ToolCalls {
            calls: vec![big_call, non_object_call],
            turn: 2,
        },
    ) else {
        panic!("expected ToolCalls");
    };
    assert_eq!(calls[0].arguments["big"].as_u64(), Some(big));
    assert_eq!(calls[1].arguments, json!([1, 2]));
}
