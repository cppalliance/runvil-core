use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use runvil::effect::{Effect, EffectAnswer, PackToolSets, ToolCallOrigin, VfsReceipt};
use runvil::harness::{Record, RecordKind};
use runvil::vfs::{Entry, FileType, PathReason, Stat, VfsError, VfsOutcome};
use runvil_types::{
    ClientTimings, ContextWindowLayout, Error, ErrorCode, ErrorFact, InferenceMetrics,
    InferenceRequest, InferenceResponse, InferenceRound, InferenceRoundId, InferenceRoundOrigin,
    Message, ModelBinding, ModelBindingOptions, ModelCatalog, ModelControlSupport, ModelControls,
    ModelDescriptor, ModelId, ModelRole, ModelWorkload, PackId, RawProviderExchange,
    SamplingTemperature, SourceSpan, ThinkingActivation, ThinkingSupport, TokenUsage, ToolCaller,
    ToolDescriptor, ToolId, ToolOutput, ToolReply,
};
use serde_json::{Value, json};

use super::{answer, decode_models, encode_models, request, restore};
use crate::inspect::StoredRecord;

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

#[test]
fn ordered_catalog_with_unknowns_and_same_name_on_two_servers() {
    let other = ModelDescriptor::new(ModelId::new("first", "shared").unwrap(), "", None, None);
    let models = (
        BTreeMap::from([
            (ModelRole::Strong, other.clone()),
            (ModelRole::Default, model()),
        ]),
        ModelCatalog::new([model(), other]).unwrap(),
    );
    let saved = encode_models(&models).unwrap();
    assert_eq!(decode_models(&saved).unwrap(), models);
    let empty = (BTreeMap::new(), ModelCatalog::empty());
    assert_eq!(
        decode_models(&encode_models(&empty).unwrap()).unwrap(),
        empty
    );
    assert!(decode_models(&json!({})).is_err());
    for (path, key) in [
        ("/catalog/1", "thinking"),
        ("/catalog/0", "controls"),
        ("/catalog/1/controls", "max_input"),
        ("/catalog/0/controls", "effort_with_budget"),
        ("/catalog/0/controls", "verified_template_switch"),
    ] {
        let mut partial = saved.clone();
        let fields = partial.pointer_mut(path).unwrap().as_object_mut().unwrap();
        assert!(fields.remove(key).is_some());
        assert_eq!(
            decode_models(&partial).unwrap_err().code,
            ErrorCode::RecorderFailed
        );
    }
    let mut conflicting = models.clone();
    conflicting.0.get_mut(&ModelRole::Strong).unwrap().context = NonZeroU32::new(400);
    assert!(encode_models(&conflicting).is_err());
    for (path, invalid) in [
        ("/roles/strong/server", json!("unknown")),
        ("/catalog/0/id/server", json!("")),
        ("/catalog/1/id", saved["catalog"][0]["id"].clone()),
        ("/catalog/0/context", json!(0)),
        ("/catalog/0/default_temperature", json!(2.5)),
        ("/catalog/0/thinking", json!("sometimes")),
        ("/catalog/0/controls/context_kind", json!("unknown")),
        ("/catalog/0/controls/max_input", json!(0)),
        ("/catalog/0/controls/max_temperature", json!(-1)),
        ("/catalog/0/controls/budget_range/start", json!(0)),
        ("/catalog/0/controls/tools", json!("maybe")),
    ] {
        let mut corrupt = saved.clone();
        *corrupt.pointer_mut(path).unwrap() = invalid;
        assert_eq!(
            decode_models(&corrupt).unwrap_err().code,
            ErrorCode::RecorderFailed
        );
    }
}

fn binding() -> ModelBinding {
    ModelBinding::new(
        "alias",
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
fn restored_role_keeps_relative_effort_and_checks_the_live_route() {
    let models = (
        BTreeMap::from([(ModelRole::Strong, model()), (ModelRole::Default, model())]),
        ModelCatalog::new([model()]).unwrap(),
    );
    let (roles, _) = decode_models(&encode_models(&models).unwrap()).unwrap();
    let info = &roles[&ModelRole::Strong];
    let role = ModelBinding::new(
        "strong",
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

    let messages = vec![Message::user("review")];
    let turn = InferenceRequest::from_binding(&selected, messages.clone(), &[]).unwrap();
    let effect = Effect::Chat {
        binding: selected.clone(),
        messages,
        after: None,
        tools: vec![],
        round: InferenceRound::new(InferenceRoundId::new(1), InferenceRoundOrigin::Infer),
        frozen_tools: None,
    };
    let chat = request(&effect).unwrap();
    let render = request(&Effect::Render {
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

    let mut changed = info.clone();
    changed.controls.max_input = NonZeroU32::new(4096);
    let refused = turn.resolve_for(&changed).unwrap_err();
    assert_eq!(refused.facts[&ErrorFact::Reason], "requirement_conflict");
}

#[test]
fn tool_checks_use_actual_definitions_and_exchanges_in_the_kept_prefix() {
    let mut info = model();
    info.controls.tools = ModelControlSupport::Unsupported;
    let binding = binding().with_catalog_info(info);
    let offered = vec![PackToolSets::new(
        PackId::parse("demo").unwrap(),
        vec![tool()],
        vec![],
    )];
    let render = request(&Effect::Render {
        entry: "start".into(),
        binding: binding.clone(),
        offered: offered.clone(),
    })
    .unwrap();
    assert_eq!(render["Render"]["offered"], json!(offered));
    let chat = |messages, tools, after| {
        request(&Effect::Chat {
            binding: binding.clone(),
            messages,
            after,
            tools,
            round: InferenceRound::new(InferenceRoundId::new(2), InferenceRoundOrigin::Chat),
            frozen_tools: None,
        })
    };
    chat(vec![Message::user("hello")], vec![], None).unwrap();
    assert!(chat(vec![], vec![Arc::new(tool())], None).is_err());
    let reply = signed_turn();
    let exchange = reply
        .exchange(vec![ToolReply::error(reply.pending_calls()[0], "missing")])
        .unwrap();
    let keep = u64::try_from(exchange.len()).unwrap();
    let error = chat(exchange, vec![], Some((InferenceRoundId::new(1), keep))).unwrap_err();
    assert_eq!(error.code, ErrorCode::RecorderFailed);
}

fn signed_turn() -> InferenceResponse {
    let mut fixture: Value = serde_json::from_str(include_str!(
        "../../../runvil-types/tests/fixtures/signed-turn.json"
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
    let mut messages = vec![Message::user("old")];
    messages.extend_from_slice(&delta);
    let effect = Effect::Chat {
        binding: binding(),
        messages,
        after: Some((InferenceRoundId::new(3), 1)),
        tools: vec![Arc::new(tool())],
        round: InferenceRound::new(InferenceRoundId::new(5), InferenceRoundOrigin::Chat),
        frozen_tools: Some(frozen.clone()),
    };
    let detail = request(&effect).unwrap();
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
    assert_eq!(request(&render).unwrap()["Render"]["offered"], json!(sets));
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
    let tool = Effect::ToolCall {
        tool: ToolId::parse("demo/ask").unwrap(),
        alias: "alias".into(),
        args: json!({"answer": 9}),
        origin: ToolCallOrigin::new("Ask", ToolCaller::Model)
            .with_entry("begin")
            .with_model("shared")
            .unwrap(),
        model: Some(model()),
        survives_stop: true,
    };
    let detail = request(&tool).unwrap();
    let call = &detail["ToolCall"];
    assert_eq!(call["origin"]["entry"], "begin");
    assert_eq!(call["model"]["id"]["server"], "second");
    assert_eq!(call["survives_stop"], true);
    let timer = Effect::Timer {
        duration: Duration::new(u64::MAX, 17),
    };
    assert_eq!(
        request(&timer).unwrap()["Timer"],
        json!({"secs": u64::MAX, "nanos": 17})
    );
}

#[test]
fn signed_mixed_output_preserves_every_item_and_local_measurement() {
    let response = signed_turn();
    let mut row = stored(&EffectAnswer::Chat(Ok(Box::new(response.clone()))), None);
    assert_eq!(row.metrics().as_ref(), response.metrics());
    let EffectAnswer::Chat(Ok(restored)) = restore(&row).unwrap() else {
        panic!("expected a successful model turn");
    };
    assert_eq!(*restored, response);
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
    row.answer.as_mut().unwrap()["Ok"]["output"]
        .as_array_mut()
        .unwrap()
        .swap(0, 1);
    row.answer.as_mut().unwrap()["Ok"]["raw"] = saved["Ok"]["raw"].clone();
    assert!(restore(&row).is_err());
    row.answer = Some(saved);
    row.record.payload["Chat"]["Ok"]["model"] = json!("changed");
    assert!(restore(&row).is_err());
    row.record.payload = EffectAnswer::Chat(Ok(restored)).record();
    row.answer = None;
    assert!(restore(&row).is_err());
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
        answer(&EffectAnswer::Chat(Ok(Box::new(response))), None)
            .unwrap_err()
            .code,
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
            super::file::decode(row.answer.as_ref().unwrap()).unwrap(),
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
    use runvil::vfs::{Origin, VfsOp, VfsRef};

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
        let mut raw = super::failure::encode(&failure).unwrap();
        assert_eq!(super::failure::decode(&raw).unwrap(), failure);
        raw["reason"] = json!("unknown backend rule");
        assert!(super::failure::decode(&raw).is_err());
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
