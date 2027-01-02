use std::borrow::Cow;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use runvil_context::{InferenceRequest, InferenceResponse, SharedItem};
use runvil_harness::effect::{Effect, EffectAnswer, PackToolSets, ToolCallRequest, VfsReceipt};
use runvil_harness::harness::{Record, RecordKind};
use runvil_harness::vfs::{Entry, FileType, PathReason, Stat, VfsError, VfsOutcome};
use runvil_types::{
    ClientTimings, ContextWindowLayout, Error, ErrorCode, ErrorFact, InferenceMetrics,
    InferenceRound, InferenceRoundId, InferenceRoundOrigin, ModelBinding, ModelBindingOptions,
    ModelControlSupport, ModelControls, ModelDescriptor, ModelId, ModelRole, ModelTarget,
    ModelWorkload, PackId, RawProviderExchange, SamplingTemperature, SourceSpan,
    ThinkingActivation, ThinkingSupport, TokenUsage, ToolCallOrigin, ToolCaller, ToolDescriptor,
    ToolId, ToolOutput, ToolReply,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{answer, matches_detail, matches_payload, request, restore, semantic_detail};
use crate::inspect::StoredRecord;

fn encode_request(effect: &Effect) -> Result<Value, Error> {
    request(effect, &effect.record())
}

fn stored(result: &EffectAnswer, file: Option<&Result<VfsOutcome, VfsError>>) -> StoredRecord {
    StoredRecord {
        record: Record {
            task_id: "0".to_owned(),
            task_seq: 3,
            kind: RecordKind::Answer,
            effect_id: Some(7),
            payload: result.record(),
        },
        answer: answer(result, file).expect("recorded answer"),
    }
}

fn model() -> ModelDescriptor {
    ModelDescriptor::new(
        ModelId::new("second", "shared").unwrap(),
        "model",
        NonZeroU32::new(8192),
        ThinkingSupport::Switchable,
    )
    .with_controls(ModelControls {
        context_kind: ContextWindowLayout::Independent,
        max_input: NonZeroU32::new(7000),
        default_max_tokens: NonZeroU32::new(2048),
        default_thinking: Some(false),
        verified_template_switch: true,
        thinking_on: ThinkingActivation::DefaultEffort,
        budget_range: Some(NonZeroU32::new(32).unwrap()..=NonZeroU32::new(1024).unwrap()),
        budget_below_max_tokens: true,
        effort_with_budget: true,
        effort_when_off: true,
        temperature: ModelControlSupport::WithoutThinking,
        max_temperature: Some(SamplingTemperature::new(1.5).unwrap()),
        tools: ModelControlSupport::Supported,
        tools_with_image_input: Some(false),
    })
    .with_kind(ModelWorkload::Chat)
    .with_provider("provider")
    .with_max_output(NonZeroU32::new(4096))
    .with_default_temperature(SamplingTemperature::new(0.73).unwrap())
    .with_images(true)
    .with_parallel_tool_calls(true)
    .with_effort_levels(vec!["low".into(), "high".into()])
    .with_default_effort("low")
    .with_adaptive_thinking(true)
    .with_voices(vec!["bob".into(), "alice".into()])
}

fn binding() -> ModelBinding {
    ModelBinding::new(
        ModelTarget::role(ModelRole::new("alias").unwrap()),
        "local",
        model().id,
        ModelBindingOptions::new()
            .with_temperature(Some(SamplingTemperature::new(1.25).unwrap()))
            .with_max_tokens(NonZeroU32::new(60))
            .with_thinking(Some(false)),
        NonZeroU32::new(1000),
    )
    .with_catalog_info(model())
}

fn tool() -> ToolDescriptor {
    ToolDescriptor::new("ask", "question", json!({"type": "object"}))
        .with_pack("demo")
        .with_wire_name("alias")
        .with_output_schema(json!({"type": "string"}))
        .with_survives_stop(true)
}

#[test]
fn member_projection_checks_the_lua_choice_but_not_the_deployment() {
    for effect in ["Chat", "Render"] {
        let saved = json!({(effect): {"binding": {
            "target":{"kind":"role_member","role":"clerks","index":2,"id":"old"},
            "id":"old","binding_options":{"effort":"low"},"alias":"clerks[2]",
            "requested_options":{"effort":"highest"},"min_context":4096,"required_thinking":true
        }}});
        let mut live = saved.clone();
        let binding = &mut live[effect]["binding"];
        binding["id"] = json!("new");
        binding["target"]["id"] = json!("new");
        binding["binding_options"]["effort"] = json!("high");
        let matches =
            |current: &Value| matches_detail(RecordKind::Effect, Some(current), Some(&saved));
        assert!(matches(&live));
        for path in [
            "target/kind",
            "target/role",
            "target/index",
            "alias",
            "requested_options/effort",
            "min_context",
            "required_thinking",
        ] {
            let mut changed = live.clone();
            *changed[effect]["binding"]
                .pointer_mut(&format!("/{path}"))
                .unwrap() = Value::Null;
            assert!(!matches(&changed), "{effect} {path}");
        }
    }
}

#[test]
fn replay_matches_an_unbound_role_but_checks_its_requirements_and_requests() {
    let logical = ModelBinding::anonymous(ModelRole::new("writer").unwrap(), Some(true))
        .with_minimum_context(NonZeroU32::new(4096))
        .with_invocation(ModelBindingOptions::new().with_effort("highest"));
    let deployed = logical.rebind(model()).unwrap();
    let effects = |binding: ModelBinding| {
        [
            (
                "Chat",
                Effect::Chat {
                    binding: binding.clone(),
                    messages: vec![SharedItem::user("review")].into(),
                    after: None,
                    tools: vec![],
                    round: InferenceRound::new(
                        InferenceRoundId::new(1),
                        InferenceRoundOrigin::Infer,
                    ),
                    frozen_tools: None,
                },
            ),
            (
                "Render",
                Effect::Render {
                    binding,
                    entry: "review".into(),
                    offered: vec![],
                },
            ),
        ]
    };
    for ((name, old), (_, replay)) in effects(deployed).into_iter().zip(effects(logical)) {
        let kind = RecordKind::Effect;
        let saved = encode_request(&old).unwrap();
        let current = encode_request(&replay).unwrap();
        assert_eq!(saved[name]["binding"]["options"]["effort"], "high");
        assert_eq!(
            saved[name]["binding"]["target"],
            json!({"kind": "role", "role": "writer"})
        );
        for key in ["id", "render_info", "options"] {
            assert_eq!(current[name]["binding"].get(key), Some(&Value::Null));
        }
        assert_eq!(current[name]["binding"]["min_context"], 4096);
        assert!(matches_detail(kind, Some(&current), Some(&saved)));
        for (key, value) in [
            ("required_thinking", json!(false)),
            ("min_context", json!(2048)),
            ("requested_options", json!({"effort":"high"})),
            ("alias", json!("judge")),
            ("alias", json!("server/name")),
            ("target", json!({"kind": "role", "role": "judge"})),
            (
                "target",
                json!({"kind": "catalog", "id": {"server": "second", "name": "shared"}}),
            ),
            ("unknown", Value::Null),
        ] {
            let mut changed = saved.clone();
            changed[name]["binding"][key] = value;
            assert!(
                !matches_detail(kind, Some(&current), Some(&changed)),
                "{name}.{key}"
            );
        }
        let mut compact = old.record();
        assert!(matches_payload(kind, &replay.record(), &compact));
        compact[name]["alias"] = json!("judge");
        assert!(!matches_payload(kind, &replay.record(), &compact));

        let mut direct = current.clone();
        let mut prior = saved.clone();
        direct[name]["binding"]["target"] =
            json!({"kind": "catalog", "id": {"server": "new", "name": "b"}});
        direct[name]["binding"]["alias"] = json!("new/b");
        prior[name]["binding"]["target"] =
            json!({"kind": "catalog", "id": {"server": "old", "name": "a"}});
        prior[name]["binding"]["alias"] = json!("old/a");
        assert!(!matches_detail(kind, Some(&direct), Some(&prior)));
        prior[name]["binding"]["target"] = direct[name]["binding"]["target"].clone();
        prior[name]["binding"]["alias"] = json!("new/b");
        assert!(!matches_detail(kind, Some(&direct), Some(&prior)));
        let mut other = replay.record();
        other[name]["alias"] = json!("new/b");
        compact[name]["alias"] = json!("old/a");
        assert!(!matches_payload(kind, &other, &compact));
        assert!(!matches_payload(kind, &replay.record(), &compact));
    }
}

#[test]
fn request_keeps_relative_effort_separate_from_the_live_route() {
    let info = model();
    let role = ModelBinding::new(
        ModelTarget::role(ModelRole::new("strong").unwrap()),
        "review",
        info.id().clone(),
        ModelBindingOptions::new().with_thinking(Some(true)),
        info.context(),
    )
    .with_catalog_info(info.clone());
    let selected = role
        .configure(ModelBindingOptions::new().with_effort("highest"), false)
        .unwrap();
    let failed = selected
        .configure(ModelBindingOptions::new().with_thinking(Some(false)), false)
        .unwrap_err();
    assert_eq!(failed.facts[&ErrorFact::Reason], "requirement_conflict");

    let messages = vec![SharedItem::user("review")];
    let turn = InferenceRequest::from_binding(&selected, messages.clone(), &[]).unwrap();
    let effect = Effect::Chat {
        binding: selected.clone(),
        messages: messages.into(),
        after: None,
        tools: vec![],
        round: InferenceRound::new(InferenceRoundId::new(1), InferenceRoundOrigin::Infer),
        frozen_tools: None,
    };
    let chat = encode_request(&effect).unwrap();
    let render = encode_request(&Effect::Render {
        entry: "start".into(),
        binding: selected,
        offered: vec![PackToolSets::new(
            PackId::parse("demo").unwrap(),
            vec![tool()],
            vec![],
        )],
    })
    .unwrap();
    let saved = &chat["Chat"]["binding"];
    assert_eq!(*saved, render["Render"]["binding"]);
    assert_eq!(saved["render_info"]["controls"], json!(info.controls));
    assert_eq!(saved["required_thinking"], true);
    assert_eq!(saved["requested_options"], json!({"effort":"highest"}));
    assert_eq!(saved["requested_options"], json!(turn.requested_options()));
    assert_eq!(saved["options"], json!(turn.options()));
    assert_eq!(saved["options"]["effort"], "high");
    assert_eq!(saved["options"]["thinking"]["type"], "adaptive");
    assert_eq!(saved["options"]["max_tokens"], 2048);
    let compact = effect.record();
    assert_eq!(compact["Chat"]["effort"], "highest");
    assert_eq!(compact["Chat"]["effective"], saved["options"]);

    let mut changed = info;
    changed.controls.max_input = NonZeroU32::new(4096);
    let refused = turn.resolve_for(&changed).unwrap_err();
    assert_eq!(refused.facts[&ErrorFact::Reason], "requirement_conflict");
}

#[test]
fn option_diagnostics_use_actual_tools_and_exchanges_in_the_kept_prefix() {
    let mut info = model();
    info.controls.tools = ModelControlSupport::Unsupported;
    let binding = binding().with_catalog_info(info);
    let offered = vec![PackToolSets::new(
        PackId::parse("demo").unwrap(),
        vec![tool()],
        vec![],
    )];
    let render = encode_request(&Effect::Render {
        entry: "start".into(),
        binding: binding.clone(),
        offered: offered.clone(),
    })
    .unwrap();
    assert_eq!(render["Render"]["offered"], json!(offered));
    let chat = |messages: Vec<SharedItem>, tools, after| {
        encode_request(&Effect::Chat {
            binding: binding.clone(),
            messages: messages.into(),
            after,
            tools,
            round: InferenceRound::new(InferenceRoundId::new(2), InferenceRoundOrigin::Chat),
            frozen_tools: None,
        })
    };
    let plain = chat(vec![SharedItem::user("hello")], vec![], None).unwrap();
    assert!(plain["Chat"]["binding"]["options"].is_object());
    let offered = chat(vec![], vec![Arc::new(tool())], None).unwrap();
    assert!(offered["Chat"]["binding"]["options"].is_null());
    let reply = signed_turn();
    let exchange = reply
        .exchange(vec![ToolReply::error(reply.pending_calls()[0], "missing")])
        .unwrap();
    let keep = u64::try_from(exchange.len()).unwrap();
    let kept = chat(exchange, vec![], Some((InferenceRoundId::new(1), keep))).unwrap();
    assert!(kept["Chat"]["binding"]["options"].is_null());
    let error = chat(vec![], vec![], Some((InferenceRoundId::new(1), keep))).unwrap_err();
    assert_eq!(error.code, ErrorCode::RecorderFailed);
    let effect = Effect::Chat {
        binding: binding.clone(),
        messages: vec![SharedItem::user("hello")].into(),
        after: None,
        tools: vec![],
        round: InferenceRound::new(InferenceRoundId::new(3), InferenceRoundOrigin::Chat),
        frozen_tools: None,
    };
    assert_eq!(
        request(&effect, &json!({"Chat": {}})).unwrap_err().code,
        ErrorCode::RecorderFailed
    );
    assert_eq!(
        request(&effect, &json!({"Chat": {"effective": "bad"}}))
            .unwrap_err()
            .code,
        ErrorCode::RecorderFailed
    );
    let deferred = Effect::Chat {
        binding: ModelBinding::anonymous(ModelRole::new("fast").unwrap(), None),
        messages: vec![SharedItem::user("hello")].into(),
        after: None,
        tools: vec![],
        round: InferenceRound::new(InferenceRoundId::new(4), InferenceRoundOrigin::Chat),
        frozen_tools: None,
    };
    let deferred_detail = encode_request(&deferred).unwrap();
    assert_eq!(
        deferred_detail["Chat"]["binding"]["options"],
        deferred.record()["Chat"]["effective"]
    );
    assert!(deferred_detail["Chat"]["binding"]["options"].is_null());
}

#[test]
fn chat_options_follow_retained_exchanges_and_current_offers() {
    let mut info = model();
    info.controls.tools = ModelControlSupport::Unsupported;
    let binding = binding().with_catalog_info(info);
    let check = |id, after, messages: &[SharedItem], tools| {
        let effect = Effect::Chat {
            binding: binding.clone(),
            messages: messages.to_vec().into(),
            after,
            tools,
            round: InferenceRound::new(InferenceRoundId::new(id), InferenceRoundOrigin::Chat),
            frozen_tools: None,
        };
        let compact = effect.record();
        let detail = request(&effect, &compact).unwrap();
        assert_eq!(
            detail["Chat"]["binding"]["options"],
            compact["Chat"]["effective"]
        );
    };
    let mut messages = vec![SharedItem::user("start")];
    check(0, None, &messages, vec![Arc::new(tool())]);
    check(1, Some((InferenceRoundId::new(0), 1)), &messages, vec![]);
    let reply = signed_turn();
    messages.extend(
        reply
            .exchange(vec![ToolReply::error(reply.pending_calls()[0], "missing")])
            .unwrap(),
    );
    let keep = u64::try_from(messages.len()).unwrap();
    check(
        2,
        Some((InferenceRoundId::new(1), 1)),
        &messages,
        vec![Arc::new(tool())],
    );
    check(3, None, &[SharedItem::user("other chat")], vec![]);
    check(4, Some((InferenceRoundId::new(2), keep)), &messages, vec![]);
    messages.truncate(1);
    check(5, Some((InferenceRoundId::new(4), 1)), &messages, vec![]);
    messages.push(SharedItem::user("new tail"));
    check(6, Some((InferenceRoundId::new(5), 1)), &messages, vec![]);
}

fn signed_turn() -> InferenceResponse {
    let mut fixture: Value = serde_json::from_str(include_str!(
        "../../../../crates/runvil-types/tests/fixtures/signed-turn.json"
    ))
    .unwrap();
    fixture["output"].as_array_mut().unwrap().push(json!({
        "role": "assistant",
        "replay": {"provider":"anthropic", "format":"item.v1", "payload":"item-2"},
        "blocks": [
            {"type":"tool_call", "executor":"provider", "id":"remote", "name":"search", "arguments":{}},
            {"type":"text", "text":"Checking."}
        ]
    }));
    serde_json::from_value::<InferenceResponse>(fixture)
        .unwrap()
        .with_metrics(
            InferenceMetrics::new()
                .with_usage(Some(TokenUsage::new(7, 3, 10)))
                .with_client(Some(ClientTimings::new(23.75))),
        )
        .with_metadata_diagnostics(vec!["notice".into()])
        .with_raw(RawProviderExchange::new(
            json!({"model":"claude"}),
            json!({"id":"turn"}),
        ))
}

#[test]
fn complete_model_and_tools_link_to_the_compact_message_delta() {
    let frozen = json!({"static_set": [tool()], "dynamic_set": []});
    let reply = signed_turn();
    let delta = reply
        .exchange(vec![ToolReply::error(reply.pending_calls()[0], "missing")])
        .unwrap();
    let mut messages = vec![SharedItem::user("old")];
    messages.extend_from_slice(&delta);
    let effect = Effect::Chat {
        binding: binding(),
        messages: messages.into(),
        after: Some((InferenceRoundId::new(3), 1)),
        tools: vec![Arc::new(tool())],
        round: InferenceRound::new(InferenceRoundId::new(5), InferenceRoundOrigin::Chat),
        frozen_tools: Some(frozen.clone()),
    };
    let detail = encode_request(&effect).unwrap();
    let chat = &detail["Chat"];
    assert_eq!(chat["binding"]["id"]["server"], "second");
    assert_eq!(chat["binding"]["description"], "local");
    assert_eq!(chat["binding"]["render_info"]["description"], "model");
    assert_eq!(
        chat["binding"]["options"]["thinking"],
        json!({"type":"disabled"})
    );
    assert!(chat["binding"]["options"].get("model").is_none());
    assert_eq!(chat["binding"]["options"]["max_tokens"], 60);
    assert_eq!(chat["binding"]["options"]["temperature"], 1.25);
    assert_eq!(chat["origin"], "chat");
    assert_eq!(chat["tools"], json!([tool()]));
    assert_eq!(chat["frozen_tools"], frozen);
    assert!(chat.get("messages").is_none());
    let compact = effect.record();
    assert_eq!(compact["Chat"]["after"], 3);
    assert_eq!(compact["Chat"]["keep"], 1);
    assert_eq!(compact["Chat"]["messages"], json!(delta));
    for (path, value) in [
        ("/Chat/round", json!(6)),
        ("/Chat/after", json!(2)),
        ("/Chat/keep", json!(0)),
        ("/Chat/max_tokens", json!(61)),
        ("/Chat/temperature", json!(0.5)),
        ("/Chat/thinking", json!(true)),
        ("/Chat/tools/0", json!("other")),
        ("/Chat/messages/0/blocks/0/replay/provider", json!("other")),
        (
            "/Chat/messages/0/blocks/0/replay/payload/signature",
            json!("changed"),
        ),
        ("/Chat/messages/0/blocks/2/arguments/path", json!("other")),
    ] {
        let mut changed = compact.clone();
        *changed.pointer_mut(path).unwrap() = value;
        assert!(
            !matches_payload(RecordKind::Effect, &compact, &changed),
            "{path}"
        );
    }
    for (key, value) in [
        ("round", json!(6)),
        ("origin", json!("infer")),
        ("tools", json!([])),
        ("frozen_tools", Value::Null),
    ] {
        let mut changed = detail.clone();
        changed["Chat"][key] = value;
        assert!(
            !matches_detail(RecordKind::Effect, Some(&detail), Some(&changed)),
            "{key}"
        );
    }
}

#[test]
fn render_offers_and_returned_sets_preserve_order_and_schemas() {
    let sets = vec![PackToolSets::new(
        PackId::parse("demo").unwrap(),
        vec![],
        vec![tool()],
    )];
    let render = Effect::Render {
        entry: "begin".into(),
        binding: binding(),
        offered: sets.clone(),
    };
    assert_eq!(
        encode_request(&render).unwrap()["Render"]["offered"],
        json!(sets)
    );
    let mut row = stored(&EffectAnswer::Render(sets.clone()), None);
    let EffectAnswer::Render(decoded) = restore(&row).unwrap() else {
        panic!("render")
    };
    assert_eq!(decoded, sets);
    row.record.payload["Render"][0]["pack"] = json!("invalid/pack");
    assert!(restore(&row).is_err());
}

#[test]
fn render_keeps_explicit_null_output_schema_distinct_from_omission() {
    let mut omitted = tool();
    omitted.output_schema = None;
    let result = EffectAnswer::Render(vec![PackToolSets::new(
        PackId::parse("demo").unwrap(),
        vec![tool().with_output_schema(Value::Null)],
        vec![omitted],
    )]);
    assert_eq!(
        restore(&stored(&result, None)).unwrap().record(),
        result.record()
    );
}

#[test]
fn tool_call_and_timer_details_preserve_caller_and_exact_duration() {
    let tool = Effect::ToolCall(ToolCallRequest {
        tool: ToolId::parse("demo/ask").unwrap(),
        alias: "alias".into(),
        args: json!({"model":"user", "provider":"user", "attribution":1, "model_decisions":[]}),
        origin: ToolCallOrigin::new("Ask", ToolCaller::Model)
            .with_entry("begin")
            .with_model("shared")
            .unwrap(),
        model: Some(model()),
        survives_stop: true,
    });
    let detail = encode_request(&tool).unwrap();
    let call = &detail["ToolCall"];
    assert_eq!(call["origin"]["entry"], "begin");
    assert_eq!(call["model"]["id"]["server"], "second");
    assert_eq!(call["survives_stop"], true);
    let compact = tool.record();
    for (original, typed) in [(&compact, false), (&detail, true)] {
        let matches = |other: &Value| {
            if typed {
                matches_detail(RecordKind::Effect, Some(original), Some(other))
            } else {
                matches_payload(RecordKind::Effect, original, other)
            }
        };
        let mut changed = original.clone();
        changed["ToolCall"]["origin"]["model"] = json!("different");
        if typed {
            changed["ToolCall"]["model"] = Value::Null;
        }
        assert!(matches(&changed));
        for path in [
            "/ToolCall/alias",
            "/ToolCall/origin/section",
            "/ToolCall/origin/entry",
            "/ToolCall/origin/caller",
            "/ToolCall/args/model",
            "/ToolCall/args/provider",
            "/ToolCall/args/attribution",
            "/ToolCall/args/model_decisions",
        ] {
            let mut mismatch = changed.clone();
            *mismatch.pointer_mut(path).unwrap() = json!("changed");
            assert!(!matches(&mismatch), "{path}");
        }
    }
    let timer = Effect::Timer {
        duration: Duration::new(u64::MAX, 17),
    };
    assert_eq!(
        encode_request(&timer).unwrap()["Timer"],
        json!({"secs": u64::MAX, "nanos": 17})
    );
}

#[test]
fn event_labels_are_scoped_to_the_model_turn() {
    let matches = |a: &Value, b: &Value| matches_payload(RecordKind::Event, a, b);
    for kind in ["assistant_reply", "assistant_tool_calls", "thinking"] {
        let original = json!({"kind":kind, "round":7, "turn":3, "model":"a", "text":"reply",
            "finish_reason":"stop", "origin":"chat", "calls":[{"arguments":{"model":"user"}}]});
        let mut changed = original.clone();
        changed["model"] = json!("b");
        assert!(matches(&original, &changed));
        for path in [
            "/round",
            "/turn",
            "/text",
            "/finish_reason",
            "/origin",
            "/calls/0/arguments/model",
        ] {
            let mut mismatch = changed.clone();
            *mismatch.pointer_mut(path).unwrap() = Value::Null;
            assert!(!matches(&original, &mismatch), "{kind}.{path}");
        }
    }
    for kind in ["request", "response"] {
        let original = json!({"kind":kind, "body":{"model":"a", "messages":[{"provider":"user"}]}});
        let mut changed = original.clone();
        changed["body"]["model"] = json!("b");
        assert!(matches(&original, &changed));
        changed["body"]["messages"][0]["provider"] = json!("different");
        assert!(!matches(&original, &changed));
    }
    let task = json!({"kind":"task_started", "args":{"model":"a", "provider":"user"}});
    let mut changed = task.clone();
    changed["args"]["model"] = json!("b");
    assert!(!matches(&task, &changed));
    let mut extra = task.clone();
    extra["attribution"] = json!("unexpected");
    assert!(!matches(&task, &extra));
}

fn test_dispatch_model() -> Box<ModelDescriptor> {
    Box::new(ModelDescriptor::new(
        ModelId::new("test", "dispatch").unwrap(),
        "test",
        None,
        None,
    ))
}

#[test]
fn signed_mixed_output_preserves_every_item_and_local_measurement() {
    let mut response = signed_turn();
    let dispatch = test_dispatch_model();
    let mut row = stored(
        &EffectAnswer::Chat(Ok((Box::new(response.clone()), dispatch.clone()))),
        None,
    );
    assert!(response.raw.take().is_some());
    assert_eq!(row.metrics().as_ref(), response.metrics());
    let EffectAnswer::Chat(Ok((restored, restored_model))) = restore(&row).unwrap() else {
        panic!("expected a successful model turn");
    };
    assert_eq!(*restored, response);
    assert_eq!(restored_model, dispatch);
    assert_eq!(restored.reasoning_content().as_deref(), Some(""));
    assert_eq!(restored.pending_calls().len(), 1);
    assert_eq!(restored.pending_calls()[0].id(), "toolu_7");
    let saved = row.answer.clone().unwrap();
    for (path, invalid) in [
        ("/Ok/output/0/blocks/0/replay/format", json!("")),
        ("/Ok/output/0/blocks/1/text", json!("changed")),
        ("/Ok/output/1/replay/provider", json!("")),
        ("/Ok/output/1/blocks/0/executor", json!("client")),
        ("/Ok/stop_reason", json!("stop")),
    ] {
        let mut corrupt = saved.clone();
        *corrupt.pointer_mut(path).unwrap() = invalid;
        row.answer = Some(corrupt);
        assert_eq!(
            restore(&row).unwrap_err().code,
            ErrorCode::RecorderFailed,
            "{path}"
        );
    }
    row.answer = Some(saved.clone());
    row.answer.as_mut().unwrap()["Ok"]["raw"]["unexpected"] = json!(true);
    assert!(restore(&row).is_err());
    row.answer = Some(saved.clone());
    row.answer.as_mut().unwrap()["Ok"]["output"]
        .as_array_mut()
        .unwrap()
        .swap(0, 1);
    assert!(restore(&row).is_err());
    row.answer = Some(saved.clone());
    row.record.payload["Chat"]["Ok"]["model"] = json!("changed");
    assert!(
        matches!(restore(&row), Ok(EffectAnswer::Chat(Ok((value, model)))) if value == restored && model == dispatch)
    );
    row.record.payload["Chat"]["Ok"]["reply"] = json!("changed");
    assert!(restore(&row).is_err());
    row.record.payload = EffectAnswer::Chat(Ok((restored, dispatch))).record();
    let mut detail = saved.clone();
    detail["Ok"]["model"] = json!("another model");
    let matches = |value: &Value| matches_detail(RecordKind::Answer, Some(&saved), Some(value));
    assert!(matches(&detail));
    for path in [
        "/Ok/stop_reason",
        "/Ok/output/0/blocks/0/replay/payload/signature",
        "/Ok/output/0/blocks/2/id",
        "/Ok/output/1/replay/provider",
    ] {
        let mut changed = detail.clone();
        *changed.pointer_mut(path).unwrap() = json!("other");
        assert!(!matches(&changed), "{path}");
    }
    detail["Ok"]["output"].as_array_mut().unwrap().swap(0, 1);
    assert!(!matches(&detail));
    row.answer = None;
    assert!(restore(&row).is_err());
}

#[test]
fn only_typed_detail_roots_accept_journal_annotations() {
    let annotations = json!({"attribution":{"provider":"test"}});
    for kind in [RecordKind::Answer, RecordKind::Effect, RecordKind::Event] {
        assert!(matches_detail(kind, None, Some(&annotations)));
        assert!(matches_detail(kind, Some(&annotations), None));
        assert!(!matches_detail(kind, None, Some(&json!({}))));
        let mut control = annotations.clone();
        control["send_after"] = json!(3);
        assert!(!matches_detail(kind, None, Some(&control)));
        assert!(matches_detail(
            kind,
            Some(&json!({"send_after":3})),
            Some(&control)
        ));
    }
    let file = Ok(VfsOutcome::Text("contents".into()));
    let error = Error::new(ErrorCode::Unavailable, "unavailable", "unavailable");
    for mut row in [
        stored(
            &EffectAnswer::Chat(Ok((Box::new(signed_turn()), test_dispatch_model()))),
            None,
        ),
        stored(&EffectAnswer::Chat(Err(error)), None),
        stored(
            &EffectAnswer::ToolCall(Ok(ToolOutput::trusted("value"))),
            None,
        ),
        stored(
            &EffectAnswer::VfsReceipt(Ok(VfsReceipt::Bytes(8))),
            Some(&file),
        ),
    ] {
        let plain = row.answer.take().unwrap();
        assert!(matches!(semantic_detail(&plain), Cow::Borrowed(_)));
        let mut annotated = plain.clone();
        annotated["attribution"] = annotations["attribution"].clone();
        assert_eq!(semantic_detail(&annotated).as_ref(), &plain);
        assert!(matches_detail(
            RecordKind::Answer,
            Some(&plain),
            Some(&annotated)
        ));
        row.answer = Some(annotated);
        assert_eq!(restore(&row).unwrap().record(), row.record.payload);
        let key = if plain.get("Ok").is_some() {
            "Ok"
        } else {
            "Err"
        };
        row.answer.as_mut().unwrap()[key]["attribution"] = json!("nested");
        assert!(!matches_detail(
            RecordKind::Answer,
            Some(&plain),
            row.answer.as_ref()
        ));
        assert!(restore(&row).is_err());
    }
}

#[test]
fn compact_tool_records_must_agree_with_full_results() {
    let mut row = stored(
        &EffectAnswer::ToolCall(Ok(ToolOutput::trusted("value"))),
        None,
    );
    assert_eq!(restore(&row).unwrap().record(), row.record.payload);
    row.record.payload["ToolCall"]["Ok"]["trust"] = json!("untrusted");
    assert!(restore(&row).is_err());
}

#[test]
fn invalid_timing_is_an_explicit_capture_error() {
    let response = InferenceResponse::text("shared", "ok")
        .unwrap()
        .with_metrics(InferenceMetrics::new().with_client(Some(ClientTimings::new(f64::NAN))));
    assert_eq!(
        answer(
            &EffectAnswer::Chat(Ok((Box::new(response), test_dispatch_model()))),
            None
        )
        .unwrap_err()
        .code,
        ErrorCode::RecorderFailed
    );
}

pub(crate) fn render_failure_records() -> (StoredRecord, StoredRecord, StoredRecord) {
    let render = Effect::Render {
        entry: "0.0".into(),
        binding: binding(),
        offered: vec![PackToolSets::new(
            PackId::parse("demo").unwrap(),
            vec![tool()],
            vec![],
        )],
    };
    let mut error = Error::from_text(ErrorCode::RequirementsUnmet, "writer context changed");
    error
        .facts
        .insert(ErrorFact::Reason, json!("capability_changed"));
    let failed = stored(&EffectAnswer::RenderFailed(error), None);
    let request = StoredRecord {
        record: Record {
            kind: RecordKind::Effect,
            payload: render.record(),
            ..failed.record.clone()
        },
        answer: Some(encode_request(&render).unwrap()),
    };
    let mut retired = failed.clone();
    retired.record.payload = json!({"RenderRefused": failed.record.payload["RenderFailed"]});
    (request, failed, retired)
}

#[test]
fn a_retired_render_answer_is_rejected_even_with_matching_detail() {
    let (_, failed, retired) = render_failure_records();
    let EffectAnswer::RenderFailed(error) = restore(&failed).unwrap() else {
        panic!("expected a fatal render failure");
    };
    let chat = stored(&EffectAnswer::Chat(Err(error.clone())), None);
    assert!(matches!(restore(&chat), Ok(EffectAnswer::Chat(Err(e))) if e == error));
    assert_eq!(
        restore(&retired).unwrap_err().code,
        ErrorCode::RecorderFailed
    );
}

#[test]
fn recorded_failure_is_distinct_from_a_codec_error() {
    let mut failure = Error::new(ErrorCode::InvalidValue, "diagnostic", "prose");
    failure.facts.insert(ErrorFact::Name, json!("bad"));
    let one = NonZeroU32::MIN;
    failure.at = SourceSpan::new("a.md", one, one, one, one);
    let row = stored(&EffectAnswer::Chat(Err(failure.clone())), None);
    assert!(matches!(restore(&row), Ok(EffectAnswer::Chat(Err(e))) if e == failure));
    let row = stored(&EffectAnswer::ToolCall(Err(failure.clone())), None);
    assert!(matches!(restore(&row), Ok(EffectAnswer::ToolCall(Err(e))) if e == failure));
    let mut render = stored(&EffectAnswer::RenderFailed(failure.clone()), None);
    assert!(matches!(restore(&render), Ok(EffectAnswer::RenderFailed(e)) if e == failure));
    render.answer = None;
    assert_eq!(
        restore(&render).unwrap_err().code,
        ErrorCode::RecorderFailed
    );

    let mut rejection = Error::new(ErrorCode::Unavailable, "rejected", "rejected");
    rejection
        .facts
        .insert(ErrorFact::Reason, json!("provider_rejected_key"));
    rejection.facts.insert(ErrorFact::HttpStatus, json!(403));
    for answer in [
        EffectAnswer::Chat(Err(rejection.clone())),
        EffectAnswer::ToolCall(Err(rejection.clone())),
    ] {
        let saved = stored(&answer, None);
        let restored = restore(&saved).unwrap();
        let restored_err = match restored {
            EffectAnswer::Chat(Err(err)) | EffectAnswer::ToolCall(Err(err)) => err,
            other => panic!("unexpected answer {other:?}"),
        };
        assert_eq!(restored_err, rejection);
        assert_eq!(restored_err.provider_rejection_status(), Some(403));
    }
    for (path, invalid) in [
        ("/Err/code", json!("unknown")),
        ("/Err/facts", json!({"Unknown": 1})),
        ("/Err/at/start_line", json!(2)),
    ] {
        let mut corrupt = row.clone();
        *corrupt.answer.as_mut().unwrap().pointer_mut(path).unwrap() = invalid;
        assert!(restore(&corrupt).is_err());
    }
}

#[test]
fn control_answers_are_self_contained_and_lua_files_recompute() {
    for control in [EffectAnswer::Timer, EffectAnswer::Dropped] {
        let mut row = stored(&control, None);
        assert_eq!(restore(&row).unwrap().record(), row.record.payload);
        row.answer = Some(json!({"attribution": {"provider": "test"}}));
        assert_eq!(restore(&row).unwrap().record(), row.record.payload);
        row.answer = Some(json!({"Ok": null}));
        assert!(restore(&row).is_err());
        row.answer = None;
        row.record.kind = RecordKind::Effect;
        assert!(restore(&row).is_err());
    }
    let lua = stored(&EffectAnswer::Vfs(Ok(VfsOutcome::Unit)), None);
    assert!(lua.answer.is_none());
    assert!(restore(&lua).is_err());
}

#[test]
fn nested_outcomes_include_contents_entries_and_pre_epoch_times() {
    let stat = Stat::new(FileType::File, 5)
        .with_mode(Some(0o640))
        .with_modified(Some(UNIX_EPOCH - Duration::new(2, 750_000_000)))
        .with_created(Some(UNIX_EPOCH + Duration::from_secs(123)));
    for outcome in [
        VfsOutcome::Unit,
        VfsOutcome::Text("hi λ".into()),
        VfsOutcome::Bytes(vec![0xff, 0, 1, 2]),
        VfsOutcome::Bytes(Vec::new()),
        VfsOutcome::Bool(false),
        VfsOutcome::Paths(vec!["x".into(), "z".into()]),
        VfsOutcome::Stat(stat.clone()),
        VfsOutcome::Entries(vec![
            Entry::new("x", stat).with_description(Some("info".into())),
        ]),
    ] {
        let receipt = VfsReceipt::of(&outcome);
        let file = Ok(outcome);
        let result = EffectAnswer::VfsReceipt(Ok(receipt.clone()));
        let row = stored(&result, Some(&file));
        assert_eq!(
            Result::<VfsOutcome, VfsError>::deserialize(row.answer.as_ref().unwrap()).unwrap(),
            file
        );
        assert!(
            matches!(restore(&row), Ok(EffectAnswer::VfsReceipt(Ok(actual))) if actual == receipt)
        );
    }
}

#[test]
fn receipt_only_or_disagreeing_file_evidence_fails_closed() {
    let result = EffectAnswer::VfsReceipt(Ok(VfsReceipt::Bytes(2)));
    assert!(answer(&result, None).is_err());
    assert!(answer(&result, Some(&Ok(VfsOutcome::Text("x".into())))).is_err());
    assert!(answer(&EffectAnswer::Timer, Some(&Ok(VfsOutcome::Unit))).is_err());
    let mut row = stored(&result, Some(&Ok(VfsOutcome::Bytes(vec![0, 255]))));
    row.record.payload["VfsReceipt"]["Ok"]["Bytes"] = json!(1);
    assert!(restore(&row).is_err());
    row.record.payload = result.record();
    row.answer = Some(json!({"Ok": {"Bytes": 2}}));
    assert!(restore(&row).is_err());
    row.answer = None;
    assert!(restore(&row).is_err());
}

#[test]
fn range_failures_round_trip_only_the_line_readers_reasons() {
    use runvil_harness::vfs::{Origin, VfsOp, VfsRef};

    let access = VfsRef::default()
        .acquire(Origin::new("range codec"))
        .unwrap();
    access.write("/file", b"line").unwrap();
    for (start, end) in [(None, Some(1)), (Some(0), None), (Some(1), Some(0))] {
        let failure = access
            .perform(&VfsOp::Read {
                path: "/file".into(),
                start,
                end,
            })
            .unwrap_err();
        assert!(matches!(failure, VfsError::InvalidRange { .. }));
        let mut raw = serde_json::to_value(&failure).unwrap();
        assert_eq!(
            serde_json::from_value::<VfsError>(raw.clone()).unwrap(),
            failure
        );
        raw["reason"] = json!("unknown backend rule");
        assert!(serde_json::from_value::<VfsError>(raw).is_err());
    }
}

#[test]
fn nested_failures_keep_structured_fields_even_when_display_omits_them() {
    let path = || "/private".to_owned();
    for failure in [
        VfsError::PermissionDenied {
            path: path(),
            reason: "rule: x".into(),
        },
        VfsError::InvalidPath {
            path: path(),
            reason: PathReason::ReservedName,
        },
        VfsError::InvalidRange {
            path: path(),
            reason: "start must be at least 1",
        },
        VfsError::NotUtf8 {
            path: path(),
            valid_up_to: 73,
        },
        VfsError::Anchor {
            path: path(),
            anchor: "abc".into(),
            count: 8,
        },
        VfsError::Io {
            path: path(),
            kind: std::io::ErrorKind::InvalidInput,
            raw_os_error: Some(13),
            message: "detail".into(),
        },
        VfsError::Backend {
            message: "custom".into(),
        },
    ] {
        let result = EffectAnswer::VfsReceipt(Err(failure.clone()));
        let mut row = stored(&result, Some(&Err(failure.clone())));
        assert!(
            matches!(restore(&row), Ok(EffectAnswer::VfsReceipt(Err(actual))) if actual == failure)
        );
        row.answer = row.record.payload.get("VfsReceipt").cloned();
        assert!(restore(&row).is_err());
    }
    let custom = VfsError::InvalidRange {
        path: path(),
        reason: "unknown backend rule",
    };
    assert!(
        answer(
            &EffectAnswer::VfsReceipt(Err(custom.clone())),
            Some(&Err(custom))
        )
        .is_err()
    );
}

#[test]
fn chat_answer_round_trips_modalities_display_name_and_deprecation() {
    let enriched = model()
        .with_display_name("Provider Model 1K")
        .with_input(runvil_types::InputModalities {
            text: Some(true),
            image: Some(true),
            pdf: Some(false),
            ..runvil_types::InputModalities::default()
        })
        .with_output(runvil_types::OutputModalities {
            text: Some(true),
            image: Some(false),
            ..runvil_types::OutputModalities::default()
        })
        .with_deprecation(runvil_types::ModelDeprecation {
            status: "deprecated".into(),
            date: Some("2026-12-01".into()),
            replacement: Some("model-v2".into()),
        });
    let bare = ModelDescriptor::new(
        ModelId::new("provider", "plain").unwrap(),
        "plain",
        None,
        None,
    );
    for expected in [enriched, bare] {
        let reply = InferenceResponse::text("model", "ok").unwrap();
        let ans = EffectAnswer::Chat(Ok((Box::new(reply), Box::new(expected.clone()))));
        let row = stored(&ans, None);
        let restored = restore(&row).expect("chat answer round-trips cleanly");
        let EffectAnswer::Chat(Ok((_, actual))) = restored else {
            panic!("expected Chat Ok");
        };
        assert_eq!(*actual, expected);
    }
}
