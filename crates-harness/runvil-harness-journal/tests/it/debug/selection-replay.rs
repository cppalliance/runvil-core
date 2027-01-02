//! A saved decision belongs to its task even if the current model would decide differently.

use runvil_context::OfflineBroker;
use runvil_types::{ModelBindingOptions, ModelRoleMember};

use super::*;
use crate::common::Capture;
use crate::debug::ECHO_RENDERS;
use crate::fixture::edit_json;

#[derive(Default)]
struct SmallBroker {
    calls: AtomicUsize,
}

impl InferenceBroker for SmallBroker {
    fn model_selection(&self) -> ModelSelection {
        ModelSelection {
            selected_model: Some(id(FLASH)),
            ..Default::default()
        }
    }

    fn catalog(&self) -> ModelCatalog {
        let model = ModelDescriptor::new(
            id(FLASH),
            "small",
            NonZeroU32::new(4096),
            ThinkingSupport::Never,
        );
        ModelCatalog::new([model]).unwrap()
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn infer(
        &self,
        request: InferenceRequest,
        _: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        let reply = if request.messages()[0]
            .content()
            .starts_with("Summarize this conversation:")
        {
            "condensed"
        } else {
            if self.calls.load(Ordering::SeqCst) == 1 {
                // The summary and the retained user fragment form one projected message.
                assert_eq!(request.messages().len(), 3);
                assert_eq!(
                    request.messages()[0].content(),
                    "Summary of the earlier conversation: condensed\n\nq2"
                );
                assert_eq!(request.messages()[1].content(), "a2");
                assert_eq!(request.messages()[2].content(), "y".repeat(3200));
            }
            "answered"
        };
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(InferenceResponse::text(FLASH, reply)))
    }
}

async fn replay_decisions(source: &str, expected: &str, origins: &[&str]) {
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let small = Arc::new(SmallBroker::default());
    let setup = journal
        .start(launch())
        .setup(small.clone(), Arc::new(FixedTimer))
        .role_models(BTreeMap::from([(
            ModelRole::new("fast").unwrap(),
            id(FLASH),
        )]));
    let parent = program("roles.md", source, setup).run().await.unwrap();
    assert_eq!(parent.result.unwrap(), expected);
    assert_eq!(small.calls.load(Ordering::SeqCst), origins.len());
    let saved = journal.stored_records(parent.run_id).unwrap();
    let requests: Vec<_> = saved
        .iter()
        .filter(|row| row.record.kind == RecordKind::Effect)
        .filter_map(|row| row.answer.as_ref()?.get("Chat"))
        .map(|chat| chat["origin"].as_str().unwrap())
        .collect();
    assert_eq!(requests, origins);

    // The larger model accepts high effort and fits the whole conversation.
    let larger = ProfileBroker::new(2048);
    for offline in [true, false] {
        let fork = journal
            .fork(parent.run_id, ForkPoint::PauseOrEnd, None)
            .unwrap();
        let setup = if offline {
            fork.setup(Arc::new(OfflineBroker), Arc::new(FixedTimer))
        } else {
            fork.setup(larger.clone(), Arc::new(FixedTimer))
                .role_models(BTreeMap::from([
                    (ModelRole::default_role(), id(PRO)),
                    (ModelRole::new("fast").unwrap(), id(PRO)),
                ]))
        };
        let replay = program("roles.md", source, setup).run().await.unwrap();
        assert_eq!(replay.result.unwrap(), expected);
        assert_eq!(larger.dispatched.load(Ordering::SeqCst), 0);
        assert_eq!(journal.stored_records(replay.run_id).unwrap(), saved);
        let usage = journal.usage_report(replay.run_id, None, None).unwrap();
        assert_eq!(usage.live_calls, 0);
        assert_eq!(usage.replayed_calls, u64::try_from(origins.len()).unwrap());
    }
}

#[tokio::test]
async fn a_missing_local_choice_keeps_other_roles_visible() {
    let source = "---\nname: roles\ndescription: Read fast\nrunvil: 0\n\
        models:\n  fast: {}\n---\n\n\
        ## Draft\n\n```lua\n\
        assert(models.get('fast').model_id == 'gemini-2.5-flash')\n\
        return models.infer('draft')\n```\n";
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let broker = SharedBroker::new(PRO, FLASH);
    let first = journal.start(launch()).setup(broker, Arc::new(FixedTimer));
    let parent = program("roles.md", source, first).run().await.unwrap();
    assert_eq!(parent.result.unwrap(), PRO);
    for selected in [PRO, "missing"] {
        let child = journal
            .fork(parent.run_id, ForkPoint::PauseOrEnd, None)
            .unwrap();
        let current = SharedBroker::new(selected, FLASH);
        let setup = child
            .setup(current.clone(), Arc::new(FixedTimer))
            .role_models(BTreeMap::from([
                (ModelRole::new("strong").unwrap(), id("unavailable")),
                (ModelRole::new("fast").unwrap(), id(FLASH)),
            ]));
        let report = program("roles.md", source, setup).run().await.unwrap();
        assert_eq!(report.result.unwrap(), PRO);
        assert_eq!(current.catalogs.load(Ordering::SeqCst), 1);
        assert!(current.calls.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_prompt_cannot_catch_a_corrupt_recorded_decision() {
    let source = "---\nname: roles\ndescription: Ignore both outcomes\nrunvil: 0\n\
        models:\n  fast: { fallback: default }\n---\n\n\
        ## Draft\n\n```lua\n\
        pcall(models.get, 'fast', { effort = 'high' })\n\
        pcall(models.get, 'default')\n\
        return models.infer('draft')\n```\n";
    let capture = Capture::new();
    let journal = capture.journal();
    let setup = journal
        .start(launch())
        .setup(Arc::new(SmallBroker::default()), Arc::new(FixedTimer));
    let parent = program("roles.md", source, setup).run().await.unwrap();
    assert_eq!(parent.result.unwrap(), "answered");
    for missing in [true, false] {
        let mut recording = capture.recording();
        let batch = recording
            .batches
            .iter_mut()
            .find(|b| b.attachments.iter().any(|f| f.group == "models"))
            .unwrap();
        if missing {
            batch.attachments.retain(|f| f.group != "models");
        } else {
            let file = batch
                .attachments
                .iter_mut()
                .find(|f| f.group == "models")
                .unwrap();
            let mut raw: serde_json::Value = serde_json::from_slice(&file.bytes).unwrap();
            let first = raw["descriptors"][0].clone();
            raw["descriptors"].as_array_mut().unwrap().push(first);
            file.bytes = serde_json::to_vec(&raw).unwrap();
        }
        assert!(matches!(
            recording
                .restore()
                .fork(parent.run_id, ForkPoint::PauseOrEnd, None),
            Err(runvil_harness_journal::JournalError::Corrupt(_))
        ));
    }
}

#[tokio::test]
async fn prompt_edit_inserting_models_available_in_replayed_prefix_replays() {
    let original = "---\nname: edit\ndescription: Constant section\nrunvil: 0\n---\n\n\
        ## Only\n\n```lua\nreturn 'same'\n```\n";
    let edited = "---\nname: edit\ndescription: Constant section\nrunvil: 0\n---\n\n\
        ## Only\n\n```lua\nlocal _ = models.available()\nreturn 'same'\n```\n";
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let setup = journal
        .start(launch())
        .setup(Arc::new(OfflineBroker), Arc::new(FixedTimer));
    let parent = program("edit.md", original, setup).run().await.unwrap();
    assert_eq!(parent.result.unwrap(), "same");

    let child = journal
        .fork(parent.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let setup = child.setup(Arc::new(OfflineBroker), Arc::new(FixedTimer));
    let replay = program("edit.md", edited, setup).run().await.unwrap();
    assert_eq!(replay.result.unwrap(), "same");
    assert_eq!(
        journal.records(parent.run_id).unwrap(),
        journal.records(replay.run_id).unwrap()
    );
}

#[tokio::test]
async fn explicit_unavailable_role_reads_nil_not_default_and_dispatches_to_live_assignment() {
    let source = "---\nname: roles\ndescription: Explicit unavailable role\nrunvil: 0\n\
        models:\n  fast: {}\n  creative: { fallback: default }\n---\n\n\
        ## Draft\n\n```lua\nvar.draft = models.infer('draft')\n```\n\n\
        ## Check\n\n```lua\n\
        local fast = models.get('fast')\n\
        local creative = models.get('creative')\n\
        return tostring(fast.model_id) .. ':' .. tostring(creative.model_id) .. ':' .. models.infer(fast, 'check')\n```\n";
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let parent_broker = SharedBroker::new(PRO, FLASH);
    let parent = program(
        "roles.md",
        source,
        journal
            .start(launch())
            .setup(parent_broker, Arc::new(FixedTimer)),
    )
    .run()
    .await
    .unwrap();
    assert_eq!(parent.result.unwrap(), format!("{FLASH}:{PRO}:{FLASH}"));

    // Fork after Draft with local catalog holding ONLY PRO, while `fast` is
    // explicitly assigned to FLASH (absent locally) and `creative` is unassigned.
    let child = journal
        .fork(
            parent.run_id,
            ForkPoint::AfterSection {
                section: "Draft".into(),
                task_id: None,
                occurrence: 1,
            },
            None,
        )
        .unwrap();
    let live_broker = SharedBroker::new(PRO, FLASH);
    let setup = child
        .setup(live_broker, Arc::new(FixedTimer))
        .role_models(BTreeMap::from([(
            ModelRole::new("fast").unwrap(),
            id("missing"),
        )]));
    let report = program("roles.md", source, setup).run().await.unwrap();
    assert_eq!(
        report.result.unwrap_err().code,
        ErrorCode::RequirementsUnmet
    );
}

struct SingleCatalog(ModelDescriptor);

impl InferenceBroker for SingleCatalog {
    fn model_selection(&self) -> ModelSelection {
        ModelSelection {
            selected_model: Some(self.0.id().clone()),
            ..Default::default()
        }
    }

    fn catalog(&self) -> ModelCatalog {
        ModelCatalog::new([self.0.clone()]).unwrap()
    }
    fn supports_streaming(&self) -> bool {
        false
    }
    fn infer(
        &self,
        _: InferenceRequest,
        _: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        Box::pin(std::future::ready(InferenceResponse::text("ok", "ok")))
    }
}

#[tokio::test]
async fn replay_reports_the_stricter_role_and_accepts_a_corrected_header_offline() {
    let source = "---\nname: roles\ndescription: Read text\nrunvil: 0\n\
        models:\n  analyst: { requires: [no-tools] }\n---\n\n\
        ## Read\n\n```lua\nreturn models.infer(models.get('analyst'), args.text)\n```\n";
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let mut model = ModelDescriptor::new(id(PRO), "plain", None, None);
    model.controls.tools = ModelControlSupport::Unsupported;
    let analyst = ModelRole::new("analyst").unwrap();
    let setup = journal
        .start(Launch {
            args: json!({"text": "private-marker"}).to_string(),
            ..launch()
        })
        .setup(Arc::new(SingleCatalog(model)), Arc::new(FixedTimer))
        .role_model(analyst.clone(), id(PRO));
    let parent = program("roles.md", source, setup).run().await.unwrap();
    assert_eq!(parent.result.unwrap(), "ok");
    let saved = journal.stored_records(parent.run_id).unwrap();
    let fork = |point| journal.fork(parent.run_id, point, None).unwrap();

    let stricter = source.replace("{ requires: [no-tools] }", "{}");
    let live = SharedBroker::new(FLASH, FLASH);
    let child = fork(ForkPoint::PauseOrEnd);
    let setup = child.setup(live.clone(), Arc::new(FixedTimer));
    let error = program("roles.md", &stricter, setup)
        .run()
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RecorderFailed);
    let info = journal.run_info(child.run_id().unwrap()).unwrap();
    assert_eq!(info.status, runvil_harness_journal::RunStatus::Failed);
    assert_eq!(info.record_count, 0);
    for message in [&error.message, &info.result.unwrap()] {
        for detail in [
            "record 0",
            "roles.md:6",
            "role 'analyst'",
            "tools unavailable",
        ] {
            assert!(message.contains(detail), "{message}");
        }
        assert!(!message.contains("private-marker"));
    }
    assert!(live.calls.lock().unwrap().is_empty());

    let corrected = source.replace("Read text", "Read without tools");
    let setup = fork(ForkPoint::PauseOrEnd).setup(Arc::new(OfflineBroker), Arc::new(FixedTimer));
    let replay = program("roles.md", &corrected, setup).run().await.unwrap();
    assert_eq!(replay.result.unwrap(), "ok");
    assert_eq!(journal.stored_records(replay.run_id).unwrap(), saved);
    let usage = journal.usage_report(replay.run_id, None, None).unwrap();
    assert_eq!((usage.replayed_calls, usage.live_calls), (1, 0));

    let setup = fork(ForkPoint::Record(0))
        .setup(live.clone(), Arc::new(FixedTimer))
        .role_model(analyst, id(FLASH));
    let restart = program("roles.md", &stricter, setup).run().await.unwrap();
    assert_eq!(restart.result.unwrap(), FLASH);
    assert_eq!(*live.calls.lock().unwrap(), [id(FLASH)]);
}

#[tokio::test]
async fn a_section_cut_can_precede_a_read_in_the_same_step_as_the_pending_request() {
    let source = "---\nname: roles\ndescription: Read during handoff\nrunvil: 0\n---\n\n\
        ## Draft\n\n```lua\nvar.draft = models.infer('draft')\n```\n\n\
        ## Review\n\n```lua\n\
        local window = models.current().context\n\
        local reply = models.infer('review')\n\
        return window .. ':' .. reply .. ':' .. models.current().context\n```\n";
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let old = ModelDescriptor::new(id(PRO), "writer", NonZeroU32::new(8192), None);
    let setup = journal
        .start(launch())
        .setup(Arc::new(SingleCatalog(old)), Arc::new(FixedTimer));
    let parent = program("roles.md", source, setup).run().await.unwrap();
    assert_eq!(parent.result.unwrap(), "8192:ok:8192");
    let original = journal.stored_records(parent.run_id).unwrap();
    let fork = journal
        .fork(
            parent.run_id,
            ForkPoint::AfterSection {
                section: "Draft".into(),
                task_id: None,
                occurrence: 1,
            },
            None,
        )
        .unwrap();
    let live = Arc::new(SmallBroker::default());
    let setup = fork.setup(live.clone(), Arc::new(FixedTimer));
    let child = program("roles.md", source, setup).run().await.unwrap();
    assert_eq!(child.result.as_ref().unwrap(), "8192:answered:4096");
    assert_eq!(live.calls.load(Ordering::SeqCst), 1);
    let saved = journal.stored_records(child.run_id).unwrap();
    let cut = fork.replayed_prefix_len();
    assert_eq!(saved[..cut], original[..cut]);
    let attempt = saved[cut..]
        .iter()
        .find_map(|row| row.answer.as_ref()?.get("attribution"))
        .unwrap();
    assert_eq!(attempt["requested_model"], FLASH);
    assert_eq!(attempt["status"], "answered");
    let offline = journal
        .fork(child.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let setup = offline.setup_offline(Error::unavailable(), Arc::new(FixedTimer));
    let replay = program("roles.md", source, setup).run().await.unwrap();
    assert_eq!(replay.result, child.result);
    assert_eq!(journal.stored_records(replay.run_id).unwrap(), saved);
}

const LOG_WINDOW: &str = "log('writer context: ' .. writer.context)";

async fn fork_writer(from: u32, to: u32, inspect: &str, minimum: Option<u32>) {
    let requirement =
        minimum.map_or_else(|| "{}".to_owned(), |n| format!("{{ min_context: {n} }}"));
    let source = format!(
        "---\nname: roles\ndescription: Write one sentence\nrunvil: 0\n\
         models:\n  writer: {requirement}\n---\n\n\
         ## Draft\n\n```lua\n\
         local writer = models.get('writer')\n\
         {inspect}\n\
         local reply = models.infer(writer, 'Write one sentence.')\n\
         return reply .. ':' .. models.get(writer).context\n```\n"
    );
    let writer = |setup: RunSetup| {
        setup.role_model_with_options(
            ModelRole::new("writer").unwrap(),
            id(PRO),
            ModelBindingOptions::new().with_effort("low"),
        )
    };
    let broker = |window| {
        let mut broker = ProfileBroker::new(2048);
        Arc::get_mut(&mut broker).unwrap().info.context = NonZeroU32::new(window);
        broker
    };
    // Logging adds an event, so each prompt needs its own recording and cut.
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let setup = journal
        .start(launch())
        .setup(broker(from), Arc::new(FixedTimer));
    let parent = program("roles.md", &source, writer(setup))
        .run()
        .await
        .unwrap();
    assert_eq!(parent.result.unwrap(), format!("low:{from}"));
    let original = journal.stored_records(parent.run_id).unwrap();
    let cut = original
        .iter()
        .position(|row| row.record.payload.pointer("/Chat/Ok").is_some())
        .unwrap();
    if inspect == LOG_WINDOW {
        assert!(original[..cut].iter().any(|row| {
            row.record.payload["kind"] == "lua"
                && row.record.payload["message"] == format!("writer context: {from}")
        }));
    }
    let binding = original[..cut]
        .iter()
        .find_map(|row| row.answer.as_ref()?.pointer("/Chat/binding"))
        .unwrap();
    assert_eq!(binding["target"]["role"], "writer");
    assert_eq!(binding["context"], from);
    assert_eq!(binding["min_context"], json!(minimum));

    let fork = journal
        .fork(parent.run_id, ForkPoint::Record(cut), None)
        .unwrap();
    let live = broker(to);
    let setup = writer(fork.setup(live.clone(), Arc::new(FixedTimer)));
    let child = program("roles.md", &source, setup).run().await.unwrap();
    let saved = journal.stored_records(child.run_id).unwrap();
    assert_eq!(saved[..cut], original[..cut]);
    assert_eq!(saved[cut].record.effect_id, original[cut].record.effect_id);
    let answer = saved[cut].answer.as_ref().unwrap();
    if minimum.is_some_and(|required| required > to) {
        let error = child.result.as_ref().unwrap_err();
        assert_eq!(error.code, ErrorCode::RequirementsUnmet);
        assert_eq!(error.facts[&ErrorFact::Reason], "model_requirements");
        assert_eq!(answer["Err"]["code"], ErrorCode::RequirementsUnmet.tag());
        assert!(answer.get("attribution").is_none());
        assert_eq!(live.dispatched.load(Ordering::SeqCst), 0);
    } else {
        assert_eq!(
            child.result.as_ref().unwrap(),
            &format!("low:{to}"),
            "{inspect}"
        );
        assert_eq!(live.dispatched.load(Ordering::SeqCst), 1);
        assert_eq!(answer["attribution"]["role"], "writer");
        assert_eq!(answer["attribution"]["status"], "answered");
    }

    let offline = journal
        .fork(child.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let setup = offline.setup_offline(Error::unavailable(), Arc::new(FixedTimer));
    let replay = program("roles.md", &source, setup).run().await.unwrap();
    assert_eq!(replay.result, child.result);
    assert_eq!(journal.stored_records(replay.run_id).unwrap(), saved);
}

#[tokio::test]
async fn logging_the_writer_window_does_not_set_a_minimum() {
    fork_writer(131_072, 8192, LOG_WINDOW, None).await;
    fork_writer(131_072, 8192, LOG_WINDOW, Some(32_768)).await;
}

#[tokio::test]
async fn reading_a_writer_does_not_pin_a_larger_or_smaller_window() {
    for inspect in [
        "",
        "local unused = writer.context",
        "local fresh = models.get(writer).context",
    ] {
        fork_writer(131_072, 8192, inspect, None).await;
        fork_writer(8192, 131_072, inspect, None).await;
    }
    fork_writer(8192, 131_072, LOG_WINDOW, None).await;
}

#[tokio::test]
async fn snapshot_handle_keeps_saved_context_while_current_and_get_refresh_after_cutoff() {
    let source = "---\nname: snap\ndescription: Snapshot vs refresh\nrunvil: 0\n---\n\n\
        ## Draft\n\n```lua\n\
        local h = models.available()[1]\n\
        models.use(h)\n\
        var.first = h.context\n```\n\n\
        ## Check\n\n```lua\n\
        models.infer('checkpoint')\nlocal cur = models.current()\n\
        local refreshed = models.get(cur)\n\
        return var.first .. ':' .. cur.context .. ':' .. refreshed.context\n```\n";
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let old_desc = ModelDescriptor::new(id(PRO), "old", NonZeroU32::new(131_072), None);
    let new_desc = ModelDescriptor::new(id(PRO), "new", NonZeroU32::new(32_768), None);
    let parent = program(
        "snap.md",
        source,
        journal
            .start(launch())
            .setup(Arc::new(SingleCatalog(old_desc)), Arc::new(FixedTimer)),
    )
    .run()
    .await
    .unwrap();
    assert_eq!(parent.result.unwrap(), "131072:131072:131072");

    let child = journal
        .fork(
            parent.run_id,
            ForkPoint::AfterSection {
                section: "Draft".into(),
                task_id: None,
                occurrence: 1,
            },
            None,
        )
        .unwrap();
    let report = program(
        "snap.md",
        source,
        child.setup(Arc::new(SingleCatalog(new_desc)), Arc::new(FixedTimer)),
    )
    .run()
    .await
    .unwrap();
    assert_eq!(report.result.unwrap(), "131072:32768:32768");
    let third = journal
        .fork(report.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let replay = program(
        "snap.md",
        source,
        third.setup_offline(Error::unavailable(), Arc::new(FixedTimer)),
    )
    .run()
    .await
    .unwrap();
    assert_eq!(replay.result.unwrap(), "131072:32768:32768");
    for omit in [true, false] {
        let broken = journal
            .fork(report.run_id, ForkPoint::PauseOrEnd, None)
            .unwrap();
        let mut setup = broken.setup_offline(Error::unavailable(), Arc::new(FixedTimer));
        assert_eq!(setup.controls.len(), 1);
        if omit {
            setup.controls.clear();
        } else {
            setup.controls[0].0.check += 1;
        }
        let error = program("snap.md", source, setup).run().await.unwrap_err();
        assert_eq!(error.code, ErrorCode::RecorderFailed);
        assert!(
            journal
                .records(broken.run_id().unwrap())
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn step_effect_skips_models_effect_and_stops_on_next_chat() {
    let source = "---\nname: step\ndescription: Step skips Models\nrunvil: 0\n---\n\n\
        ## Only\n\n```lua\n\
        local _ = models.available()\n\
        local h = models.get('default')\n\
        local a = models.infer(h, 'first')\n\
        return a .. ':' .. models.infer(h, 'second')\n```\n";
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let session = journal.start(launch());
    session.set_stop_condition(runvil_harness_journal::StopCondition::NextEffect { task_id: None });
    let broker = SharedBroker::new(PRO, FLASH);
    let report = program(
        "step.md",
        source,
        session.setup(broker.clone(), Arc::new(FixedTimer)),
    )
    .run()
    .await
    .unwrap();
    assert!(report.result.unwrap_err().is_canceled());
    let hit = session.breakpoint_hit().expect("NextEffect hit");
    assert!(
        hit.reason.contains("stepped chat effect"),
        "expected step to skip Models and stop on chat, got: {}",
        hit.reason
    );
    assert_eq!(broker.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_caught_effort_refusal_replays_before_default_inference() {
    let source = "---\nname: roles\ndescription: Fall back to default\nrunvil: 0\n\
        models:\n  fast: {}\n---\n\n\
        ## Draft\n\n```lua\n\
        local ok, err = pcall(models.use, 'fast', { effort = 'high' })\n\
        assert(not ok and err.reason == 'unsupported_setting')\n\
        assert(models.current().name == 'default')\n\
        return models.infer('fallback')\n```\n";
    replay_decisions(source, "answered", &["infer"]).await;
}

#[tokio::test]
async fn near_limit_compaction_replays_the_summary_before_the_chat() {
    let source = "---\nname: roles\ndescription: Compact near the limit\nrunvil: 0\n---\n\n\
        ## Draft\n\n```lua\n\
        context:user(string.rep('x', 9600))\n\
        context:assistant('a1')\n\
        context:user('q2')\n\
        context:assistant('a2')\n\
        context:user(string.rep('y', 3200))\n\
        return models.loop()\n```\n";
    replay_decisions(source, "answered", &["infer", "chat"]).await;
}

#[tokio::test]
async fn only_the_unanswered_parallel_request_uses_the_current_fast_model() {
    let source = "---\nname: roles\ndescription: Parallel replies\nrunvil: 0\n\
        models:\n  fast: {}\n---\n\n\
        ## Draft\n\n```lua\n\
        local r = tasks.fanout('../Worker', {'a', 'b'})\n\
        return r[1].text .. ':' .. r[2].text\n```\n\n\
        ## Worker\n\n```lua\n\
        local writer = models.get('fast')\n\
        assert(writer.context == nil)\n\
        local reply = models.infer(writer, item)\n\
        assert(writer.context == nil)\n\
        return reply .. ':' .. tostring(models.get(writer).context)\n```\n";
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let mut old = SharedBroker::new(PRO, FLASH);
    Arc::get_mut(&mut old).unwrap().yield_first = true;
    let setup = journal
        .start(launch())
        .setup(old.clone(), Arc::new(FixedTimer));
    let parent = program("roles.md", source, setup).run().await.unwrap();
    assert_eq!(parent.result.unwrap(), format!("{FLASH}:nil:{FLASH}:nil"));
    assert_eq!(*old.calls.lock().unwrap(), [id(FLASH), id(FLASH)]);

    let records = journal.stored_records(parent.run_id).unwrap();
    let chats: Vec<_> = records
        .iter()
        .enumerate()
        .map(|(i, row)| (i, &row.record))
        .filter(|(_, record)| record.payload.get("Chat").is_some())
        .collect();
    let [(_, left), (_, right), (both, first), (cut, pending)] = chats[..] else {
        panic!("expected two requests and two answers");
    };
    assert_eq!(left.kind, RecordKind::Effect);
    assert_eq!(right.kind, RecordKind::Effect);
    assert_eq!(first.kind, RecordKind::Answer);
    assert_eq!(pending.kind, RecordKind::Answer);
    assert_eq!(first.effect_id, right.effect_id);
    assert_eq!(pending.effect_id, left.effect_id);

    // Both writers saw an unknown window. Both can use the new deployment.
    let fork = journal
        .fork(parent.run_id, ForkPoint::Record(both), None)
        .unwrap();
    let live = ProfileBroker::new(2048);
    let setup = fork
        .setup(live.clone(), Arc::new(FixedTimer))
        .role_model_with_options(
            ModelRole::new("fast").unwrap(),
            id(PRO),
            ModelBindingOptions::new().with_effort("low"),
        );
    let child = program("roles.md", source, setup).run().await.unwrap();
    assert_eq!(child.result.unwrap(), "low:8192:low:8192");
    assert_eq!(live.dispatched.load(Ordering::SeqCst), 2);
    let copied = journal.stored_records(child.run_id).unwrap();
    assert_eq!(copied[..both], records[..both]);
    super::super::replay_complete(&journal, child.run_id).await;

    // Keep the second writer's answer and replace only the first.
    let fork = journal
        .fork(parent.run_id, ForkPoint::Record(cut), None)
        .unwrap();
    let current = SharedBroker::new(FLASH, PRO);
    let setup = fork.setup(current.clone(), Arc::new(FixedTimer));
    let child = program("roles.md", source, setup).run().await.unwrap();
    assert_eq!(*current.calls.lock().unwrap(), [id(PRO)]);
    assert_eq!(child.result.unwrap(), format!("{PRO}:nil:{FLASH}:nil"));
    let copied = journal.stored_records(child.run_id).unwrap();
    assert_eq!(copied[..cut], records[..cut]);
    let usage = journal.usage_report(child.run_id, None, None).unwrap();
    assert_eq!((usage.replayed_calls, usage.live_calls), (1, 1));
}

#[tokio::test]
async fn a_writer_keeps_its_saved_handle_across_join_and_dispatches_with_the_active_catalog() {
    let source = "---\nname: roles\ndescription: Join a writer\nrunvil: 0\n\
        models:\n  writer: { fallback: default }\n  editor: { fallback: default }\n---\n\n\
        ## Main\n\n```lua\n\
        tasks.concurrency(1)\n\
        local writer = models.use('writer', { effort = 'low' })\n\
        local before = writer.context\n\
        local task = tasks.spawn('../Child')\n\
        local child = tasks.join({task})[1]\n\
        assert(child.ok and child.result == 'low', tostring(child.result))\n\
        local reply = models.infer('write')\n\
        assert(before == 8192 and writer.context == before)\n\
        local active = models.current().context\n\
        assert(models.get(writer).context == active)\n\
        local editor = models.get('editor', { effort = 'high' })\n\
        return reply .. ':' .. active .. ':' .. models.infer(editor, 'edit')\n```\n\n\
        ## Child\n\n```lua\nreturn models.infer('draft')\n```\n";
    let run = |setup| async move {
        let harness = program("roles.md", source, setup);
        timeout(Duration::from_secs(5), harness.run())
            .await
            .expect("join timed out")
            .unwrap()
    };
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let old = ProfileBroker::new(2048);
    let parent = run(journal
        .start(launch())
        .setup(old.clone(), Arc::new(FixedTimer)))
    .await;
    assert_eq!(parent.result.unwrap(), "low:8192:high");
    assert_eq!(old.dispatched.load(Ordering::SeqCst), 3);
    let original = journal.stored_records(parent.run_id).unwrap();
    let cut = original
        .iter()
        .position(|row| row.record.payload.pointer("/Chat/Ok").is_some())
        .expect("child Chat answer");

    let mut live = ProfileBroker::new(2048);
    Arc::get_mut(&mut live).unwrap().info.context = NonZeroU32::new(4096);
    let fork = journal
        .fork(parent.run_id, ForkPoint::Record(cut), None)
        .unwrap();
    let resumed = run(fork.setup(live.clone(), Arc::new(FixedTimer))).await;
    assert_eq!(resumed.result.as_ref().unwrap(), "low:4096:high");
    assert_eq!(live.dispatched.load(Ordering::SeqCst), 3);
    let saved = journal.stored_records(resumed.run_id).unwrap();
    assert_eq!(saved[..cut], original[..cut]);
    let chats: Vec<_> = saved
        .iter()
        .filter(|row| row.record.payload.get("Chat").is_some())
        .collect();
    let [pending, child, write, written, edit, edited] = chats[..] else {
        panic!("expected the child, resumed writer and editor rounds");
    };
    assert_eq!(pending.record.effect_id, original[cut].record.effect_id);
    assert_ne!(pending.record.task_id, write.record.task_id);
    assert_eq!(write.record.task_id, edit.record.task_id);
    for (request, answer, role, context, effort) in [
        (pending, child, "writer", 8192, "low"),
        (write, written, "writer", 4096, "low"),
        (edit, edited, "editor", 4096, "high"),
    ] {
        assert_eq!(request.record.effect_id, answer.record.effect_id);
        let binding = &request.answer.as_ref().unwrap()["Chat"]["binding"];
        assert_eq!(binding["target"]["role"], role);
        assert_eq!(binding["context"], context);
        let attempt = &answer.answer.as_ref().unwrap()["attribution"];
        assert_eq!(attempt["role"], role);
        assert_eq!(attempt["slug"], format!("gemini/{PRO}"));
        assert_eq!(attempt["status"], "answered");
        assert_eq!(attempt["effective"]["effort"], effort);
    }

    let copy = journal
        .fork(resumed.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let replay = run(copy.setup_offline(Error::unavailable(), Arc::new(FixedTimer))).await;
    assert_eq!(replay.result, resumed.result);
    assert_eq!(journal.stored_records(replay.run_id).unwrap(), saved);
}

#[derive(Default)]
struct ReplacementBroker {
    calls: AtomicUsize,
    fail: bool,
}

impl InferenceBroker for ReplacementBroker {
    fn model_selection(&self) -> ModelSelection {
        ModelSelection {
            selected_model: Some(id(PRO)),
            ..Default::default()
        }
    }

    fn catalog(&self) -> ModelCatalog {
        let model =
            ModelDescriptor::new(id(PRO), "replacement", None, None).with_provider("provider-b");
        ModelCatalog::new([model]).unwrap()
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn infer(
        &self,
        request: InferenceRequest,
        _: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(request.model(), &id(PRO));
        let fail = self.fail;
        Box::pin(async move {
            if fail {
                return Err(Error::phrased(ErrorCode::Transport));
            }
            let mut reply = InferenceResponse::text(request.model().name(), "new reply")?;
            reply.reported_model = Some("C".into());
            Ok(reply)
        })
    }
}

#[tokio::test]
async fn an_unanswered_request_keeps_its_binding_but_the_answer_names_the_live_provider() {
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let setup = journal
        .start(launch())
        .setup(SharedBroker::new(FLASH, FLASH), Arc::new(FixedTimer));
    let parent = roles(setup).run().await.unwrap();
    assert_eq!(parent.result.unwrap(), format!("{FLASH}:{FLASH}"));
    let original = journal.stored_records(parent.run_id).unwrap();
    let cut = original
        .iter()
        .rposition(|row| row.record.payload.pointer("/Chat/Ok").is_some())
        .unwrap();
    let request = original[..cut]
        .iter()
        .find(|row| row.record.effect_id == original[cut].record.effect_id)
        .unwrap()
        .answer
        .as_ref()
        .unwrap();
    assert_eq!(request["Chat"]["binding"]["id"]["name"], FLASH);
    assert!(request.get("attribution").is_none());
    assert_eq!(
        original[cut].answer.as_ref().unwrap()["attribution"],
        json!({"role":"fast","slug":format!("gemini/{FLASH}"),"provider": "gemini", "requested_model": FLASH, "status": "answered"})
    );

    for fail in [false, true] {
        let fork = journal
            .fork(parent.run_id, ForkPoint::Record(cut), None)
            .unwrap();
        let broker = Arc::new(ReplacementBroker {
            fail,
            ..Default::default()
        });
        let setup = fork.setup(broker.clone(), Arc::new(FixedTimer));
        let child = roles(setup).run().await.unwrap();
        assert_eq!(broker.calls.load(Ordering::SeqCst), 1);
        let rows = journal.stored_records(child.run_id).unwrap();
        assert_eq!(rows[..cut], original[..cut]);
        assert_eq!(rows[cut].record.kind, RecordKind::Answer);
        assert_eq!(rows[cut].record.effect_id, original[cut].record.effect_id);
        let detail = rows[cut].answer.as_ref().unwrap();
        if fail {
            assert!(child.result.is_err());
            assert_eq!(detail["Err"]["code"], ErrorCode::Transport.tag());
            assert_eq!(
                detail["attribution"],
                json!({"role":"fast","slug":format!("gemini/{PRO}"),"provider": "provider-b", "requested_model": PRO, "status": "failed"})
            );
        } else {
            assert_eq!(child.result.unwrap(), format!("{FLASH}:new reply"));
            assert_eq!(detail["Ok"]["model"], PRO);
            assert_eq!(
                detail["attribution"],
                json!({"role":"fast","slug":format!("gemini/{PRO}"),"provider": "provider-b", "requested_model": PRO,
                       "reported_model": "C", "status": "answered"})
            );
        }

        let copy = journal
            .fork(child.run_id, ForkPoint::PauseOrEnd, None)
            .unwrap();
        let setup = copy.setup(Arc::new(OfflineBroker), Arc::new(FixedTimer));
        let replay = roles(setup).run().await.unwrap();
        assert_eq!(replay.result.is_err(), fail);
        assert_eq!(journal.stored_records(replay.run_id).unwrap(), rows);
    }
    assert_eq!(journal.stored_records(parent.run_id).unwrap(), original);
}

#[tokio::test]
async fn pending_member_keeps_its_effort_and_index_across_reorder_and_shrink() {
    let source = "---\nname: roles\ndescription: Compare members\nrunvil: 0\n\
        models:\n  clerks: { multiple: true }\n---\n\n\
        ## Draft\n\n```lua\n\
        local saved = models.get_all('clerks')[2]\n\
        local pending = models.infer(saved, 'pending')\n\
        local fresh = models.get_all('clerks')\n\
        return pending .. ':' .. models.infer(saved, 'saved') .. ':' .. #fresh .. ':' .. models.infer(fresh[#fresh], 'fresh')\n```\n";
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let clerks = ModelRole::new("clerks").unwrap();
    let member = |level: &str| ModelRoleMember {
        id: id(PRO),
        options: ModelBindingOptions::new().with_effort(level),
    };
    let setup = journal
        .start(launch())
        .setup(ProfileBroker::new(2048), Arc::new(FixedTimer))
        .role_list(clerks.clone(), vec![member("low"), member("high")]);
    let parent = program("roles.md", source, setup).run().await.unwrap();
    assert_eq!(parent.result.unwrap(), "high:high:2:high");
    let rows = journal.stored_records(parent.run_id).unwrap();
    let cut = rows
        .iter()
        .position(|row| row.record.payload.pointer("/Chat/Ok").is_some())
        .unwrap();
    for list in [vec![member("high"), member("low")], vec![member("low")]] {
        let count = list.len();
        let fork = journal
            .fork(parent.run_id, ForkPoint::Record(cut), None)
            .unwrap();
        let setup = fork
            .setup(ProfileBroker::new(1024), Arc::new(FixedTimer))
            .role_list(clerks.clone(), list);
        let child = program("roles.md", source, setup).run().await.unwrap();
        assert_eq!(child.result.unwrap(), format!("high:high:{count}:low"));
        let copied = journal.stored_records(child.run_id).unwrap();
        assert_eq!(rows[..cut], copied[..cut]);
        let attempts: Vec<_> = copied
            .iter()
            .filter_map(|row| row.answer.as_ref()?.get("attribution"))
            .collect();
        assert_eq!(attempts.len(), 3);
        for (attempt, (index, effort)) in
            attempts
                .into_iter()
                .zip([(2, "high"), (2, "high"), (count, "low")])
        {
            assert_eq!(attempt["role"], "clerks");
            assert_eq!(attempt["member_index"], index);
            assert_eq!(attempt["slug"], format!("gemini/{PRO}"));
            assert_eq!(attempt["effective"]["effort"], effort);
            assert_eq!(attempt["effective"]["max_tokens"], 1024);
        }
        super::super::replay_complete(&journal, child.run_id).await;
    }
}

#[tokio::test]
async fn saved_singleton_and_scalar_follow_the_declaration_not_the_accessor() {
    let source = "---\nname: roles\ndescription: Follow scalar only\nrunvil: 0\n\
        models:\n  clerks: { multiple: true }\n  writer: {}\n---\n\n\
        ## Draft\n\n```lua\n\
        local clerk = models.get('clerks')\nlocal writer = models.get_all('writer')[1]\n\
        local a = models.infer(clerk, 'pending')\n\
        return a .. ':' .. models.infer(writer, 'writer') .. ':' .. models.infer(clerk, 'saved')\n```\n";
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let assign = |setup: RunSetup, name| {
        setup
            .role_model(ModelRole::new("writer").unwrap(), id(name))
            .role_list(
                ModelRole::new("clerks").unwrap(),
                vec![ModelRoleMember {
                    id: id(name),
                    options: ModelBindingOptions::new(),
                }],
            )
    };
    let setup = journal
        .start(launch())
        .setup(SharedBroker::new(PRO, FLASH), Arc::new(FixedTimer));
    let parent = program("roles.md", source, assign(setup, FLASH))
        .run()
        .await
        .unwrap();
    assert_eq!(parent.result.unwrap(), format!("{FLASH}:{FLASH}:{FLASH}"));
    let rows = journal.stored_records(parent.run_id).unwrap();
    let cut = rows
        .iter()
        .position(|row| row.record.payload.pointer("/Chat/Ok").is_some())
        .unwrap();
    let fork = || {
        journal
            .fork(parent.run_id, ForkPoint::Record(cut), None)
            .unwrap()
    };
    let setup = fork().setup(SharedBroker::new(PRO, FLASH), Arc::new(FixedTimer));
    let child = program("roles.md", source, assign(setup, PRO))
        .run()
        .await
        .unwrap();
    assert_eq!(child.result.unwrap(), format!("{FLASH}:{PRO}:{FLASH}"));
    let saved = journal.stored_records(child.run_id).unwrap();
    assert_eq!(
        saved[cut].answer.as_ref().unwrap()["attribution"]["member_index"],
        1
    );
    let missing = Arc::new(ReplacementBroker::default());
    let setup = fork().setup(missing.clone(), Arc::new(FixedTimer));
    let error = program("roles.md", source, assign(setup, PRO))
        .run()
        .await
        .unwrap()
        .result
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RequirementsUnmet);
    assert_eq!(error.facts[&ErrorFact::Reason], "model_absent");
    assert_eq!(missing.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn replay_ignores_diagnostic_labels_but_checks_the_same_names_in_prompt_content() {
    let source = "---\nname: roles\ndescription: Compare quotes\nrunvil: 0\n---\n\n\
        ## Draft\n\n```lua\n\
        context:user('Get a quote')\n\
        local quote = { model = 'sedan', provider = 'dealer', attribution = 'author', model_decisions = 'manual' }\n\
        context:user(json.encode(quote))\n\
        return models.loop()\n```\n";
    let capture = Capture::new();
    let journal = capture.journal();
    let setup = journal
        .start(launch())
        .setup(Arc::new(ReplacementBroker::default()), Arc::new(FixedTimer));
    let parent = program("roles.md", source, setup).run().await.unwrap();
    assert_eq!(parent.result.unwrap(), "new reply");

    // The compact answer gets its model label from the typed answer.
    let mut recording = capture.recording();
    let mut changed = 0;
    for entry in recording.entries_mut() {
        edit_json(&mut entry.body, |row| {
            if row["payload"].get("Chat").is_none() && row["payload"]["kind"] != "assistant_reply" {
                return;
            }
            for (path, label) in [
                ("/answer/Chat/binding/id/name", "request-label"),
                ("/answer/Chat/binding/provider", "request-provider"),
                ("/answer/Ok/model", "detail-label"),
                ("/answer/attribution/provider", "answer-provider"),
                ("/answer/attribution/requested_model", "requested-label"),
                ("/answer/attribution/reported_model", "reported-label"),
                ("/payload/model", "event-label"),
            ] {
                if let Some(value) = row.pointer_mut(path) {
                    *value = json!(label);
                }
            }
            changed += 1;
        });
    }
    assert_eq!(changed, 3);
    let journal = recording.restore();
    assert!(
        journal
            .records(parent.run_id)
            .unwrap()
            .iter()
            .any(|row| { row.payload.pointer("/Chat/Ok/model") == Some(&json!("detail-label")) })
    );
    super::super::replay_complete(&journal, parent.run_id).await;

    let broker = SharedBroker::new(PRO, FLASH);
    for value in ["sedan", "dealer", "author", "manual"] {
        let fork = journal
            .fork(parent.run_id, ForkPoint::PauseOrEnd, None)
            .unwrap();
        let setup = fork.setup(broker.clone(), Arc::new(FixedTimer));
        let edited = source.replace(value, "changed");
        let error = program("roles.md", &edited, setup).run().await.unwrap_err();
        assert_eq!(error.code, ErrorCode::RecorderFailed);
        assert!(
            error.message.contains("replay diverged"),
            "{value}: {error}"
        );
    }
    assert_eq!(broker.catalogs.load(Ordering::SeqCst), 4);
    assert!(broker.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn reading_effort_order_keeps_high_eligible_on_both_sides_of_render() {
    let source = "---\nname: roles\ndescription: Check live effort levels\nrunvil: 0\n\
        uses: [acme/echo]\n---\n\n\
        ## Draft\n\n```lua\n\
        local h = models.get('default', {effort = 'high'})\n\
        assert(h.effort_levels[1] == 'low')\n\
        tools.offer('echo/say')\ncontext:user('go')\n\
        local reply = models.loop(h)\n\
        assert(h.effort_levels[1] == 'low')\n\
        return reply .. ':' .. models.get(h).effort_levels[1]\n```\n";
    let host = Echo {
        calls: Arc::new(AtomicUsize::new(0)),
        barrier: Arc::new(Barrier::new(1)),
    }
    .host("roles.md", source);
    let prompt = host.parse("roles.md").unwrap();
    let run = |setup| Harness::new(host.clone(), prompt.clone(), setup);
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let setup = journal
        .start(launch())
        .setup(ProfileBroker::new(2048), Arc::new(FixedTimer));
    let parent = run(setup).run().await.unwrap();
    assert_eq!(parent.result.unwrap(), "high:low");
    let rows = journal.stored_records(parent.run_id).unwrap();
    let answer = |kind: &str| {
        rows.iter()
            .position(|row| {
                row.record.kind == RecordKind::Answer && row.record.payload.get(kind).is_some()
            })
            .unwrap()
    };
    let render = answer("Render");
    let chat = answer("Chat");
    assert!(render + 1 < chat);
    for cut in [render, render + 1, chat] {
        let renders = ECHO_RENDERS.get() + usize::from(cut == render);
        let mut live = ProfileBroker::new(2048);
        Arc::get_mut(&mut live)
            .unwrap()
            .info
            .effort_levels
            .reverse();
        let fork = journal
            .fork(parent.run_id, ForkPoint::Record(cut), None)
            .unwrap();
        let child = run(fork.setup(live.clone(), Arc::new(FixedTimer)))
            .run()
            .await
            .unwrap();
        assert_eq!(child.result.as_ref().unwrap(), "high:high", "cut={cut}");
        assert_eq!(live.dispatched.load(Ordering::SeqCst), 1, "cut={cut}");
        assert_eq!(ECHO_RENDERS.get(), renders, "cut={cut}");
        let saved = journal.stored_records(child.run_id).unwrap();
        assert_eq!(saved[..cut], rows[..cut]);
        let attempt = &saved[chat].answer.as_ref().unwrap()["attribution"];
        assert_eq!(attempt["role"], "default");
        assert_eq!(attempt["status"], "answered");
        assert_eq!(attempt["effective"]["effort"], "high");
        let fork = journal
            .fork(child.run_id, ForkPoint::PauseOrEnd, None)
            .unwrap();
        let replay = run(fork.setup_offline(Error::unavailable(), Arc::new(FixedTimer)))
            .run()
            .await
            .unwrap();
        assert_eq!(replay.result, child.result);
        assert_eq!(journal.stored_records(replay.run_id).unwrap(), saved);
        assert_eq!(ECHO_RENDERS.get(), renders, "offline cut={cut}");
    }
}

#[tokio::test]
async fn recorded_tools_replay_but_pending_render_and_chat_check_the_live_pin() {
    for handle in ["models.available()[1]", "models.get('default')"] {
        let source = format!(
            "---\nname: roles\ndescription: Check pending work\nrunvil: 0\n\
             uses: [acme/echo]\nmodels: {{ default: {{ requires: [no-tools] }} }}\n---\n\n\
             ## Draft\n\n```lua\n\
             local h = models.get({handle}, {{effort='high'}})\n\
             tools.offer('echo/say')\ncontext:user('go')\n\
             return models.loop(h)\n```\n"
        );
        let host = Echo {
            calls: Arc::new(AtomicUsize::new(0)),
            barrier: Arc::new(Barrier::new(1)),
        }
        .host("roles.md", &source);
        let prompt = host.parse("roles.md").unwrap();
        let run = |setup| Harness::new(host.clone(), prompt.clone(), setup);
        let journal = Journal::open(Path::new(":memory:")).unwrap();
        let setup = journal
            .start(launch())
            .setup(ProfileBroker::new(2048), Arc::new(FixedTimer));
        let parent = run(setup).run().await.unwrap();
        assert_eq!(parent.result.unwrap(), "high");
        let rows = journal.records(parent.run_id).unwrap();
        let renders = ECHO_RENDERS.get();
        let mut live = ProfileBroker::new(2048);
        Arc::get_mut(&mut live).unwrap().info.controls.tools =
            runvil_types::ModelControlSupport::Unsupported;
        let fork = |point| {
            journal
                .fork(parent.run_id, point, None)
                .unwrap()
                .setup(live.clone(), Arc::new(FixedTimer))
        };
        let complete = run(fork(ForkPoint::PauseOrEnd)).run().await.unwrap();
        assert_eq!(complete.result.unwrap(), "high");
        for kind in ["Render", "Chat"] {
            let cut = rows
                .iter()
                .position(|r| r.kind == RecordKind::Answer && r.payload.get(kind).is_some())
                .unwrap();
            let child = run(fork(ForkPoint::Record(cut))).run().await.unwrap();
            let error = child.result.unwrap_err();
            assert!(
                error.message.contains("tools unavailable"),
                "{handle} {kind}: {error}"
            );
        }
        assert_eq!(live.dispatched.load(Ordering::SeqCst), 0);
        assert_eq!(ECHO_RENDERS.get(), renders);
    }
}

#[tokio::test]
async fn pending_member_is_checked_before_render_or_chat_runs() {
    let source = "---\nname: roles\ndescription: Render for a member\nrunvil: 0\n\
        uses: [acme/echo]\nmodels:\n  clerks: { multiple: true, min: 0 }\n---\n\n\
        ## Draft\n\n```lua\n\
        tools.offer('echo/say')\ncontext:user('go')\n\
        return models.loop(models.get_all('clerks')[2])\n```\n";
    let host = Echo {
        calls: Arc::new(AtomicUsize::new(0)),
        barrier: Arc::new(Barrier::new(1)),
    }
    .host("roles.md", source);
    let prompt = host.parse("roles.md").unwrap();
    let run = |setup| Harness::new(host.clone(), prompt.clone(), setup);
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let members = ["low", "high"].map(|effort| ModelRoleMember {
        id: id(PRO),
        options: ModelBindingOptions::new().with_effort(effort),
    });
    let setup = journal
        .start(launch())
        .setup(ProfileBroker::new(2048), Arc::new(FixedTimer))
        .role_list(ModelRole::new("clerks").unwrap(), members.into());
    let parent = run(setup).run().await.unwrap();
    assert_eq!(parent.result.unwrap(), "high");
    let rows = journal.records(parent.run_id).unwrap();
    for kind in ["Render", "Chat"] {
        let cut = rows
            .iter()
            .position(|r| r.kind == RecordKind::Answer && r.payload.get(kind).is_some())
            .unwrap();
        let fork = || {
            journal
                .fork(parent.run_id, ForkPoint::Record(cut), None)
                .unwrap()
        };
        let renders = ECHO_RENDERS.get();
        let missing = Arc::new(SmallBroker::default());
        let child = run(fork().setup(missing.clone(), Arc::new(FixedTimer)))
            .run()
            .await
            .unwrap();
        let error = child.result.unwrap_err();
        assert_eq!(error.code, ErrorCode::RequirementsUnmet);
        assert_eq!(error.facts[&ErrorFact::Reason], "model_absent");
        assert_eq!(missing.calls.load(Ordering::SeqCst), 0);
        let mut incompatible = ProfileBroker::new(2048);
        Arc::get_mut(&mut incompatible).unwrap().info =
            ModelDescriptor::new(id(PRO), "disabled", None, ThinkingSupport::Never);
        let child = run(fork().setup(incompatible.clone(), Arc::new(FixedTimer)))
            .run()
            .await
            .unwrap();
        assert!(child.result.is_err());
        assert_eq!(incompatible.dispatched.load(Ordering::SeqCst), 0);
        let mut changed = ProfileBroker::new(2048);
        Arc::get_mut(&mut changed).unwrap().info.controls.tools =
            runvil_types::ModelControlSupport::Unsupported;
        let child = run(fork().setup(changed.clone(), Arc::new(FixedTimer)))
            .run()
            .await
            .unwrap();
        let error = child.result.unwrap_err();
        assert!(
            error.message.contains("clerks[2]") && error.message.contains("tools unavailable"),
            "{error}"
        );
        assert_eq!(changed.dispatched.load(Ordering::SeqCst), 0);
        assert_eq!(ECHO_RENDERS.get(), renders);
    }
}

#[tokio::test]
async fn fork_around_render_answer_dispatches_chat_to_replacement_model() {
    let source = "---\nname: roles\ndescription: Render then chat\nrunvil: 0\nuses: [acme/echo]\n---\n\n\
        ## Draft\n\n```lua\n\
        tools.offer('echo/say')\n\
        context:user('go')\n\
        return models.loop()\n```\n";
    let host = Echo {
        calls: Arc::new(AtomicUsize::new(0)),
        barrier: Arc::new(Barrier::new(1)),
    }
    .host("roles.md", source);
    let prompt = host.parse("roles.md").unwrap();
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let initial = SharedBroker::new(FLASH, FLASH);
    let parent = Harness::new(
        host.clone(),
        prompt.clone(),
        journal
            .start(launch())
            .setup(initial.clone(), Arc::new(FixedTimer)),
    )
    .run()
    .await
    .unwrap();
    assert_eq!(parent.result.unwrap(), FLASH);

    let records = journal.records(parent.run_id).unwrap();
    let render_answer = records
        .iter()
        .position(|r| r.kind == RecordKind::Answer && r.payload.get("Render").is_some())
        .expect("recorded render answer");

    for cut in [render_answer, render_answer + 1] {
        let replacement = SharedBroker::new(PRO, FLASH);
        let fork = journal
            .fork(parent.run_id, ForkPoint::Record(cut), None)
            .unwrap();
        let child = Harness::new(
            host.clone(),
            prompt.clone(),
            fork.setup(replacement.clone(), Arc::new(FixedTimer)),
        )
        .run()
        .await
        .unwrap();
        assert_eq!(child.result.unwrap(), PRO, "cut={cut}");
        assert_eq!(*replacement.calls.lock().unwrap(), [id(PRO)], "cut={cut}");
    }
}

#[tokio::test]
async fn handoff_failure_is_terminal_even_with_a_saved_catalog() {
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let source = "---\nname: roles\ndescription: Test\nrunvil: 0\nuses: [acme/echo]\n---\n\n\
        ## Main\n\n```lua\nstore.write('ready','yes')\nlocal t = tasks.spawn('../Child')\nreturn tasks.join({t})[1].result\n```\n\n\
        ## Child\n\n```lua\ntools.offer('echo/say')\ncontext:user('go')\n\
        local ok, result = pcall(models.loop)\nif not ok then store.write('fallback','bad') return 'caught' end\nreturn result\n```\n";
    let host = Echo {
        calls: Arc::new(AtomicUsize::new(0)),
        barrier: Arc::new(Barrier::new(1)),
    }
    .host("roles.md", source);
    let prompt = host.parse("roles.md").unwrap();
    let run = |setup| Harness::new(host.clone(), prompt.clone(), setup);
    let parent = run(journal
        .start(launch())
        .setup(SharedBroker::new(FLASH, FLASH), Arc::new(FixedTimer)));
    assert!(parent.control().send("unread".into()));
    ECHO_RENDERS.set(0);
    let parent = parent.run().await.unwrap();
    assert_eq!(parent.result.unwrap(), FLASH);
    assert_eq!(ECHO_RENDERS.get(), 1, "the live parent must render");
    let rows = journal.records(parent.run_id).unwrap();
    let fork = |id, point| journal.fork(id, point, None).unwrap();
    let ready = rows
        .iter()
        .position(|r| r.kind == RecordKind::Answer && r.payload.get("Vfs").is_some())
        .unwrap()
        + 1;
    let invalid = run(fork(parent.run_id, ForkPoint::Record(ready))
        .setup(SharedBroker::new(PRO, FLASH), Arc::new(FixedTimer))
        .role_model(ModelRole::new("strong").unwrap(), id("missing")))
    .run()
    .await
    .unwrap();
    assert_eq!(
        invalid.result.as_ref().unwrap_err().code,
        ErrorCode::RequirementsUnmet
    );
    let copy = run(fork(invalid.run_id, ForkPoint::PauseOrEnd)
        .setup(SharedBroker::new(PRO, FLASH), Arc::new(FixedTimer)))
    .run()
    .await
    .unwrap();
    assert_eq!(copy.result, invalid.result);
    assert_eq!(ECHO_RENDERS.get(), 1);

    // Zero-trailing-record fatal handoff while Engine is still in Phase::Fresh
    // (after the early inbox_message at record 0) must still replay fatally.
    assert_eq!(rows[0].payload["kind"], "inbox_message");
    let fresh_invalid = run(fork(parent.run_id, ForkPoint::Record(1))
        .setup(SharedBroker::new(PRO, FLASH), Arc::new(FixedTimer))
        .role_model(ModelRole::new("strong").unwrap(), id("missing")))
    .run()
    .await
    .unwrap();
    assert_eq!(
        fresh_invalid.result.as_ref().unwrap_err().code,
        ErrorCode::RequirementsUnmet
    );
    assert_eq!(journal.records(fresh_invalid.run_id).unwrap().len(), 1);
    let fresh_broker = SharedBroker::new(PRO, FLASH);
    let mut fresh_parent = fresh_invalid.run_id;
    for _ in 0..2 {
        let fresh_copy = run(fork(fresh_parent, ForkPoint::PauseOrEnd)
            .setup(fresh_broker.clone(), Arc::new(FixedTimer)))
        .run()
        .await
        .unwrap();
        assert_eq!(fresh_copy.result, fresh_invalid.result);
        assert_eq!(fresh_copy.unread, ["unread"]);
        assert_eq!(ECHO_RENDERS.get(), 1);
        assert!(fresh_broker.calls.lock().unwrap().is_empty());
        fresh_parent = fresh_copy.run_id;
    }
    // Explicit Record(1) on fresh_invalid excludes the cut-position Control::Fail so retry succeeds.
    let fresh_retry =
        run(fork(fresh_invalid.run_id, ForkPoint::Record(1))
            .setup(fresh_broker, Arc::new(FixedTimer)))
        .run()
        .await
        .unwrap();
    assert_eq!(fresh_retry.result.unwrap(), PRO);
    assert_eq!(ECHO_RENDERS.get(), 2);

    for kind in ["Render", "Chat"] {
        let at = rows
            .iter()
            .position(|r| r.kind == RecordKind::Effect && r.payload.get(kind).is_some())
            .unwrap();
        for cut in [at, at + 1] {
            let renders = ECHO_RENDERS.get();
            let reason = Error::from_text(ErrorCode::Unavailable, "offline child");
            let child = run(fork(parent.run_id, ForkPoint::Record(cut))
                .setup_offline(reason.clone(), Arc::new(FixedTimer)))
            .run()
            .await
            .unwrap();
            assert_eq!(child.result, Err(reason.clone()));
            let saved = journal.stored_records(child.run_id).unwrap();
            assert!(
                !saved
                    .iter()
                    .any(|r| r.record.payload.to_string().contains("fallback"))
            );
            let mut id = child.run_id;
            let broker = SharedBroker::new(PRO, FLASH);
            for _ in 0..2 {
                let copy = run(
                    fork(id, ForkPoint::PauseOrEnd).setup(broker.clone(), Arc::new(FixedTimer))
                )
                .run()
                .await
                .unwrap();
                assert_eq!(copy.result, child.result);
                assert_eq!(copy.unread, ["unread"]);
                assert_eq!(journal.stored_records(copy.run_id).unwrap(), saved);
                id = copy.run_id;
            }
            assert_eq!(child.unread, ["unread"]);
            assert_eq!(
                saved
                    .iter()
                    .filter(|r| r.record.payload["kind"] == "task_abandoned")
                    .count(),
                1
            );
            for request in saved.iter().filter(|r| r.record.kind == RecordKind::Effect) {
                assert_eq!(
                    saved
                        .iter()
                        .filter(|r| r.record.kind == RecordKind::Answer
                            && r.record.effect_id == request.record.effect_id)
                        .count(),
                    1
                );
            }
            assert!(broker.calls.lock().unwrap().is_empty());
            assert_eq!(ECHO_RENDERS.get(), renders, "{kind} cut at {cut}");
            let retry =
                run(fork(child.run_id, ForkPoint::Record(cut)).setup(broker, Arc::new(FixedTimer)))
                    .run()
                    .await
                    .unwrap();
            assert_eq!(retry.result.unwrap(), PRO);
        }
    }
    assert!(invalid.result.unwrap_err().message.contains("strong"));
}

#[tokio::test]
async fn fresh_offline_refusal_replays_deterministically_through_journal() {
    let source = "---\nname: roles\ndescription: Offline refusal\nrunvil: 0\n---\n\n\
        ## Draft\n\n```lua\n\
        pcall(function() models.infer('hello') end)\n\
        return 'caught'\n```\n";
    let reason = Error::from_text(ErrorCode::Unavailable, "offline refusal");
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let parent = program(
        "roles.md",
        source,
        journal
            .start(launch())
            .setup_offline(reason.clone(), Arc::new(FixedTimer)),
    )
    .run()
    .await
    .unwrap();
    assert_eq!(parent.result, Err(reason.clone()));
    let saved = journal.stored_records(parent.run_id).unwrap();

    for use_live_broker in [false, true] {
        let broker = SharedBroker::new(PRO, FLASH);
        let fork = journal
            .fork(parent.run_id, ForkPoint::PauseOrEnd, None)
            .unwrap();
        let setup = if use_live_broker {
            fork.setup(broker.clone(), Arc::new(FixedTimer))
        } else {
            fork.setup_offline(reason.clone(), Arc::new(FixedTimer))
        };
        let replay = program("roles.md", source, setup).run().await.unwrap();
        assert_eq!(
            replay.result,
            Err(reason.clone()),
            "use_live_broker={use_live_broker}"
        );
        assert_eq!(
            journal.stored_records(replay.run_id).unwrap(),
            saved,
            "use_live_broker={use_live_broker}"
        );
        assert!(broker.calls.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn complete_replay_of_decided_run_with_withdrawn_effects_keeps_result_when_catalog_changes() {
    let source = "---\nname: loop\ndescription: Decided in one step\nrunvil: 0\n---\n\n\
        ## Main\n\n```lua\n\
        local stored = tasks.spawn('../Store')\n\
        local fast = tasks.spawn('../Fast')\n\
        local _t, _ok, result = tasks.join_any({ fast }, { timeout = 30 })\n\
        tasks.cancel(stored)\n\
        return result\n```\n\n\
        ## Store\n\n```lua\n\
        store.write('slow.md', 'never')\n\
        return 'stored'\n```\n\n\
        ## Fast\n\n```lua\n\
        return 'fast'\n```\n";
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let initial = SharedBroker::new(FLASH, FLASH);
    let parent = program(
        "loop.md",
        source,
        journal.start(launch()).setup(initial, Arc::new(FixedTimer)),
    )
    .run()
    .await
    .unwrap();
    assert_eq!(parent.result.unwrap(), "fast");
    let saved = journal.stored_records(parent.run_id).unwrap();

    let replacement = Arc::new(ReplacementBroker::default());
    let fork = journal
        .fork(parent.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let replay = program(
        "loop.md",
        source,
        fork.setup(replacement.clone(), Arc::new(FixedTimer)),
    )
    .run()
    .await
    .unwrap();
    assert_eq!(replay.result.unwrap(), "fast");
    assert_eq!(replacement.calls.load(Ordering::SeqCst), 0);
    assert_eq!(journal.stored_records(replay.run_id).unwrap(), saved);
}

#[tokio::test]
async fn a_fresh_missing_id_precedes_invalid_arguments_and_model_gaps() {
    let broker = SharedBroker::new(PRO, FLASH);
    let setup = RunSetup::new(
        Arc::new(MemoryRecorder::new()),
        broker.clone(),
        Arc::new(FixedTimer),
    )
    .args("[]")
    .selected_model(id("missing"));
    let source = ROLES.replace("fast: { fallback: default }", "writer: {}");
    let report = program("roles.md", &source, setup).run().await.unwrap();
    let error = report.result.unwrap_err();
    assert_eq!(error.code, ErrorCode::RequirementsUnmet);
    assert_eq!(error.facts[&ErrorFact::Reason], "model_absent");
    assert!(broker.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn completed_prefix_ignores_invalid_live_choices_but_pending_pin_requires_its_id() {
    let source = "---\nname: pinned\ndescription: Catalog pin\nrunvil: 0\n---\n\n\
        ## Main\n\n```lua\nreturn models.infer(models.available()[1], 'question')\n```\n";
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let parent = program(
        "roles.md",
        source,
        journal
            .start(launch())
            .setup(SharedBroker::new(PRO, FLASH), Arc::new(FixedTimer)),
    )
    .run()
    .await
    .unwrap();
    assert_eq!(parent.result.unwrap(), FLASH);
    let replacement = Arc::new(ReplacementBroker::default());
    let full = journal
        .fork(parent.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let setup = full
        .setup(replacement.clone(), Arc::new(FixedTimer))
        .selected_model(id("missing"));
    assert_eq!(
        program("roles.md", source, setup)
            .run()
            .await
            .unwrap()
            .result
            .unwrap(),
        FLASH
    );

    let records = journal.stored_records(parent.run_id).unwrap();
    let cut = records
        .iter()
        .position(|row| row.record.payload.pointer("/Chat/Ok").is_some())
        .unwrap();
    let available = SharedBroker::new(PRO, PRO);
    let fork = journal
        .fork(parent.run_id, ForkPoint::Record(cut), None)
        .unwrap();
    let setup = fork.setup(available.clone(), Arc::new(FixedTimer));
    let child = program("roles.md", source, setup).run().await.unwrap();
    assert_eq!(child.result.unwrap(), FLASH);
    assert_eq!(*available.calls.lock().unwrap(), [id(FLASH)]);

    let pending = journal
        .fork(parent.run_id, ForkPoint::Record(cut), None)
        .unwrap();
    let setup = pending.setup(replacement.clone(), Arc::new(FixedTimer));
    let error = program("roles.md", source, setup)
        .run()
        .await
        .unwrap()
        .result
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RequirementsUnmet);
    assert_eq!(error.facts[&ErrorFact::Reason], "model_absent");
    assert_eq!(replacement.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn invalid_startup_selection_can_be_restarted_at_record_zero() {
    let source = "---\nname: roles\ndescription: Simple infer\nrunvil: 0\n---\n\n\
        ## Draft\n\n```lua\n\
        return models.infer('hello')\n```\n";
    for missing_role in [false, true] {
        let journal = Journal::open(Path::new(":memory:")).unwrap();
        let broker = SharedBroker::new(PRO, FLASH);
        let setup = journal
            .start(launch())
            .setup(broker.clone(), Arc::new(FixedTimer));
        let setup = if missing_role {
            setup.role_model(ModelRole::new("strong").unwrap(), id("absent-strong"))
        } else {
            setup
                .selected_model(id("absent-default"))
                .role_models(BTreeMap::new())
        };
        let failed = program("roles.md", source, setup).run().await.unwrap();
        assert_eq!(
            failed.result.unwrap_err().code,
            ErrorCode::RequirementsUnmet,
            "missing_role={missing_role}"
        );

        let fork = journal
            .fork(failed.run_id, ForkPoint::Record(0), None)
            .expect("zero-record fork of invalid startup must succeed");
        let restarted = program(
            "roles.md",
            source,
            fork.setup(broker.clone(), Arc::new(FixedTimer)),
        )
        .run()
        .await
        .unwrap();
        assert_eq!(restarted.result.unwrap(), PRO);
    }
}

struct MeasuredBroker {
    model: SingleCatalog,
    calls: AtomicUsize,
}

impl MeasuredBroker {
    fn new(window: u32) -> Arc<Self> {
        Arc::new(Self {
            model: SingleCatalog(ModelDescriptor::new(
                id(FLASH),
                "measured",
                NonZeroU32::new(window),
                ThinkingSupport::Never,
            )),
            calls: AtomicUsize::new(0),
        })
    }
}

impl InferenceBroker for MeasuredBroker {
    fn model_selection(&self) -> ModelSelection {
        self.model.model_selection()
    }

    fn catalog(&self) -> ModelCatalog {
        self.model.catalog()
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn infer(
        &self,
        request: InferenceRequest,
        _: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        use runvil_context::TokenBudget;
        use runvil_types::{InferenceMetrics, TokenUsage};

        self.calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(request.model(), &id(FLASH));
        let reply = match request.messages() {
            [first] => {
                assert_eq!(first.content(), "x".repeat(11_000));
                let usage = TokenUsage::new(100, 5, 105);
                InferenceResponse::text(FLASH, "ok").map(|reply| {
                    reply.with_metrics(InferenceMetrics::new().with_usage(Some(usage)))
                })
            }
            [first, reply, next] => {
                assert_eq!(first.content(), "x".repeat(11_000));
                assert_eq!(reply.content(), "ok");
                assert_eq!(next.content(), "y".repeat(4000));
                let budget = TokenBudget::new(&self.model.0, request.options().max_tokens);
                assert!(
                    request
                        .projection()
                        .precheck(request.model(), budget, None)
                        .is_err()
                );
                InferenceResponse::text(FLASH, "done")
            }
            _ => panic!("expected the original conversation, without compaction"),
        };
        Box::pin(std::future::ready(reply))
    }
}

#[tokio::test]
async fn a_pending_loop_reuses_recorded_usage_only_until_a_catalog_switch() {
    use runvil_harness::harness::Control;

    // The measured prefix plus new text fits both windows. The full estimate
    // exceeds even the original allowance of 3584 tokens.
    let source = "---\nname: roles\ndescription: Resume a measured loop\nrunvil: 0\n---\n\n\
        ## Draft\n\n```lua\n\
        context:user(string.rep('x', 11000))\n\
        assert(models.loop() == 'ok')\n\
        local marker = tasks.spawn('../Marker')\n\
        context:user(string.rep('y', 4000))\n\
        local ok, reply = pcall(models.loop)\n\
        assert(tasks.join({marker})[1].ok)\n\
        if ok then return reply end\n\
        return reply.kind .. ':' .. reply.reason\n```\n\n\
        ## Marker\n\n```lua\n\
        store.write('marker', 'ready')\n\
        log('second round pending')\n\
        return 'ready'\n```\n";
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let run = async |setup| {
        let report = program("roles.md", source, setup).run().await.unwrap();
        let rows = journal.stored_records(report.run_id).unwrap();
        (report, rows)
    };
    let fork = |parent, cut| journal.fork(parent, ForkPoint::Record(cut), None).unwrap();
    let initial = MeasuredBroker::new(4096);
    let (parent, original) = run(journal
        .start(launch())
        .setup(initial.clone(), Arc::new(FixedTimer)))
    .await;
    assert_eq!(parent.result.unwrap(), "done");
    assert_eq!(initial.calls.load(Ordering::SeqCst), 2);
    let cut = original
        .iter()
        .rposition(|row| row.record.payload.pointer("/Chat/Ok").is_some())
        .unwrap();

    let equal = MeasuredBroker::new(4096);
    let (child, saved) =
        run(fork(parent.run_id, cut).setup(equal.clone(), Arc::new(FixedTimer))).await;
    assert_eq!(child.result.unwrap(), "done");
    assert_eq!(equal.calls.load(Ordering::SeqCst), 1);
    assert_eq!(saved, original);
    let usage = journal.usage_report(child.run_id, None, None).unwrap();
    assert_eq!((usage.replayed_calls, usage.live_calls), (1, 1));
    assert_eq!(usage.calls[0].total_tokens, 105);
    assert_eq!(
        saved[cut].answer.as_ref().unwrap()["attribution"]["status"],
        "answered"
    );

    // The inline file answer lets Marker log before the Harness polls Chat.
    // Switching before that step puts the switch strictly inside the next cut.
    let switch = original[..cut]
        .iter()
        .rposition(|row| matches!(row.record.kind, RecordKind::Effect | RecordKind::Answer))
        .unwrap()
        + 1;
    assert!(
        original[switch..cut]
            .iter()
            .any(|row| { row.record.payload["message"] == "second round pending" })
    );
    let deny = async |parent, at, recut| {
        let live = MeasuredBroker::new(3072);
        let setup = fork(parent, at).setup(live.clone(), Arc::new(FixedTimer));
        if recut {
            let [(point, Control::Catalog(catalog, selection))] = setup.controls.as_slice() else {
                panic!("expected the earlier same-ID window change");
            };
            assert_eq!(point.after, u64::try_from(switch).unwrap());
            assert_eq!(catalog, &live.catalog());
            assert_eq!(selection, &live.model_selection());
        } else {
            assert!(setup.controls.is_empty());
        }
        let (child, saved) = run(setup).await;
        assert_eq!(child.result.unwrap(), "context_exhausted:precheck");
        assert_eq!(live.calls.load(Ordering::SeqCst), 0);
        assert_eq!(saved[..cut], original[..cut]);
        assert_eq!(saved[cut].record.effect_id, original[cut].record.effect_id);
        let refusal = saved[cut].answer.as_ref().unwrap();
        assert_eq!(refusal["Err"]["code"], ErrorCode::ContextExhausted.tag());
        assert_eq!(refusal["Err"]["facts"]["Reason"], "precheck");
        assert!(refusal.get("attribution").is_none());
        assert!(
            saved[cut..]
                .iter()
                .all(|row| row.record.kind != RecordKind::Effect)
        );
        (child.run_id, saved)
    };
    let (_, refused) = deny(parent.run_id, cut, false).await;
    let (switched, earlier) = deny(parent.run_id, switch, false).await;
    assert_eq!(earlier, refused);
    let (retry, recut) = deny(switched, cut, true).await;
    assert_eq!(recut, refused);

    let offline = journal.fork(retry, ForkPoint::PauseOrEnd, None).unwrap();
    let (replay, records) =
        run(offline.setup_offline(Error::unavailable(), Arc::new(FixedTimer))).await;
    assert_eq!(replay.result.unwrap(), "context_exhausted:precheck");
    assert_eq!(records, recut);
}

#[tokio::test]
async fn unanswered_standalone_infer_skips_loop_context_precheck_on_replay() {
    let source = "---\nname: roles\ndescription: Oversized infer\nrunvil: 0\n---\n\n\
        ## Draft\n\n```lua\n\
        return models.infer(string.rep('x', 20000))\n```\n";
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let first = Arc::new(SmallBroker::default());
    let parent = program(
        "roles.md",
        source,
        journal
            .start(launch())
            .setup(first.clone(), Arc::new(FixedTimer)),
    )
    .run()
    .await
    .unwrap();
    assert_eq!(parent.result.unwrap(), "answered");
    assert_eq!(first.calls.load(Ordering::SeqCst), 1);

    let records = journal.records(parent.run_id).unwrap();
    let cut = records
        .iter()
        .rposition(|r| r.kind == RecordKind::Answer && r.payload.get("Chat").is_some())
        .expect("recorded chat answer");
    let second = Arc::new(SmallBroker::default());
    let fork = journal
        .fork(parent.run_id, ForkPoint::Record(cut), None)
        .unwrap();
    let child = program(
        "roles.md",
        source,
        fork.setup(second.clone(), Arc::new(FixedTimer)),
    )
    .run()
    .await
    .unwrap();
    assert_eq!(child.result.unwrap(), "answered");
    assert_eq!(second.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn clearing_inherited_selected_model_leaves_default_unbound() {
    let source = "---\nname: roles\ndescription: Default fallback\nrunvil: 0\n---\n\n\
        ## Draft\n\n```lua\n\
        return models.infer('hello')\n```\n";
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let broker = SharedBroker::new(PRO, FLASH);

    let mut ordinary = RunSetup::new(
        Arc::new(MemoryRecorder::new()),
        broker.clone(),
        Arc::new(FixedTimer),
    );
    ordinary.selected_model = None;
    let ordinary_report = program("roles.md", source, ordinary).run().await.unwrap();
    assert_eq!(
        ordinary_report.result.unwrap_err().code,
        ErrorCode::ModelRequired
    );

    let mut recorded = journal
        .start(launch())
        .setup(broker.clone(), Arc::new(FixedTimer));
    recorded.selected_model = None;
    let recorded_report = program("roles.md", source, recorded).run().await.unwrap();
    assert_eq!(
        recorded_report.result.unwrap_err().code,
        ErrorCode::ModelRequired
    );
    assert!(broker.calls.lock().unwrap().is_empty());

    let replay_broker = SharedBroker::new(PRO, FLASH);
    let fork = journal
        .fork(recorded_report.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let replayed = program(
        "roles.md",
        source,
        fork.setup(replay_broker.clone(), Arc::new(FixedTimer)),
    )
    .run()
    .await
    .unwrap();
    assert_eq!(replayed.result.unwrap_err().code, ErrorCode::ModelRequired);
    assert!(replay_broker.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn offline_refusal_transitions_across_forks_replay_deterministically() {
    let source = "---\nname: roles\ndescription: Two sections\nrunvil: 0\n---\n\n\
        ## Prep\n\n```lua\n\
        store.write('flag.txt', 'ok')\n\
        ```\n\n\
        ## Ask\n\n```lua\n\
        store.write('ask.txt', 'ok')\n\
        pcall(function() models.infer('hello') end)\n\
        return 'caught'\n```\n";
    let reason_a = Error::from_text(ErrorCode::Unavailable, "offline a");
    let reason_b = Error::from_text(ErrorCode::Unavailable, "offline b");

    // 1. Offline parent -> empty-catalog OfflineBroker child -> replay child.
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let parent = program(
        "roles.md",
        source,
        journal
            .start(launch())
            .setup_offline(reason_a.clone(), Arc::new(FixedTimer)),
    )
    .run()
    .await
    .unwrap();
    assert_eq!(parent.result, Err(reason_a.clone()));
    let child_fork = journal
        .fork(
            parent.run_id,
            ForkPoint::AfterSection {
                section: "Prep".into(),
                task_id: None,
                occurrence: 1,
            },
            None,
        )
        .unwrap();
    let child = program(
        "roles.md",
        source,
        child_fork.setup(Arc::new(OfflineBroker), Arc::new(FixedTimer)),
    )
    .run()
    .await
    .unwrap();
    assert_eq!(child.result.unwrap(), "caught");
    let replay = program(
        "roles.md",
        source,
        journal
            .fork(child.run_id, ForkPoint::PauseOrEnd, None)
            .unwrap()
            .setup_offline(reason_b.clone(), Arc::new(FixedTimer)),
    )
    .run()
    .await
    .unwrap();
    assert_eq!(replay.result.unwrap(), "caught");

    // 2. Empty-catalog OfflineBroker parent -> setup_offline child -> replay child.
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let parent = program(
        "roles.md",
        source,
        journal
            .start(launch())
            .setup(Arc::new(OfflineBroker), Arc::new(FixedTimer)),
    )
    .run()
    .await
    .unwrap();
    assert_eq!(parent.result.unwrap(), "caught");
    let child = program(
        "roles.md",
        source,
        journal
            .fork(
                parent.run_id,
                ForkPoint::AfterSection {
                    section: "Prep".into(),
                    task_id: None,
                    occurrence: 1,
                },
                None,
            )
            .unwrap()
            .setup_offline(reason_b.clone(), Arc::new(FixedTimer)),
    )
    .run()
    .await
    .unwrap();
    assert_eq!(child.result, Err(reason_b.clone()));
    let replay = program(
        "roles.md",
        source,
        journal
            .fork(child.run_id, ForkPoint::PauseOrEnd, None)
            .unwrap()
            .setup_offline(reason_a.clone(), Arc::new(FixedTimer)),
    )
    .run()
    .await
    .unwrap();
    assert_eq!(replay.result, Err(reason_b.clone()));
}

#[tokio::test]
async fn fork_right_after_render_failed_answer_preserves_original_error_on_catalog_change() {
    struct DenyRender;
    impl runvil_harness::harness::LiveServices for DenyRender {
        fn prepare_render(&self, _: &[runvil_types::PackId]) -> Result<(), Error> {
            Err(Error::from_text(ErrorCode::ToolBackend, "render denied"))
        }
    }
    let source = "---\nname: roles\ndescription: Denied render\nrunvil: 0\nuses: [acme/echo]\n---\n\n\
        ## Draft\n\n```lua\n\
        tools.offer('echo/say')\n\
        context:user('go')\n\
        return models.loop()\n```\n";
    let host = Echo {
        calls: Arc::new(AtomicUsize::new(0)),
        barrier: Arc::new(Barrier::new(1)),
    }
    .host("roles.md", source);
    let prompt = host.parse("roles.md").unwrap();
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let parent = Harness::new(
        host.clone(),
        prompt.clone(),
        journal
            .start(launch())
            .setup(SharedBroker::new(FLASH, FLASH), Arc::new(FixedTimer))
            .live_services(Arc::new(DenyRender)),
    )
    .run()
    .await
    .unwrap();
    let expected = parent.result.unwrap_err();
    assert_eq!(expected.code, ErrorCode::ToolBackend);

    let records = journal.records(parent.run_id).unwrap();
    let render_failed = records
        .iter()
        .position(|r| r.kind == RecordKind::Answer && r.payload.get("RenderFailed").is_some())
        .expect("recorded render failure answer");
    let replacement = Arc::new(ReplacementBroker::default());
    let fork = journal
        .fork(parent.run_id, ForkPoint::Record(render_failed + 1), None)
        .unwrap();
    let child = Harness::new(
        host,
        prompt,
        fork.setup(replacement.clone(), Arc::new(FixedTimer)),
    )
    .run()
    .await
    .unwrap();
    assert_eq!(child.result.unwrap_err(), expected);
    assert_eq!(replacement.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn custom_job_roles_replay_and_swap_deployments_across_fork() {
    let source = "---\nname: jobs\ndescription: Custom writer and judge roles\nrunvil: 0\n\
        models:\n  writer: {}\n  judge: {}\n---\n\n\
        ## Draft\n\n```lua\n\
        var.draft = models.infer(models.get('writer'), 'draft')\n```\n\n\
        ## Review\n\n```lua\n\
        return var.draft .. ':' .. models.infer(models.get('judge'), 'review')\n```\n";
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let alternate = ModelId::new("test", "alternate").unwrap();
    let writer_role = ModelRole::new("writer").unwrap();
    let judge_role = ModelRole::new("judge").unwrap();

    let parent_broker = SharedBroker::new(PRO, FLASH);
    let parent_setup = journal
        .start(launch())
        .setup(parent_broker.clone(), Arc::new(FixedTimer))
        .role_models(BTreeMap::from([
            (writer_role.clone(), id(PRO)),
            (judge_role.clone(), id(FLASH)),
        ]));
    let parent = program("roles.md", source, parent_setup)
        .run()
        .await
        .unwrap();
    assert_eq!(parent.result.unwrap(), format!("{PRO}:{FLASH}"));
    assert_eq!(*parent_broker.calls.lock().unwrap(), [id(PRO), id(FLASH)]);

    // Full replay matches with different live assignments for `writer` and `judge`.
    let replay_broker = SharedBroker::new(PRO, FLASH);
    let full = journal
        .fork(parent.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let full_setup = full
        .setup(replay_broker.clone(), Arc::new(FixedTimer))
        .role_models(BTreeMap::from([
            (writer_role.clone(), alternate.clone()),
            (judge_role.clone(), id(PRO)),
        ]));
    let replayed = program("roles.md", source, full_setup).run().await.unwrap();
    assert_eq!(replayed.result.unwrap(), format!("{PRO}:{FLASH}"));
    assert!(replay_broker.calls.lock().unwrap().is_empty());

    // Fork after Draft swaps `judge`'s live deployment to `alternate`.
    let live_broker = SharedBroker::new(PRO, FLASH);
    let partial = journal
        .fork(
            parent.run_id,
            ForkPoint::AfterSection {
                section: "Draft".into(),
                task_id: None,
                occurrence: 1,
            },
            None,
        )
        .unwrap();
    let partial_setup = partial
        .setup(live_broker.clone(), Arc::new(FixedTimer))
        .role_models(BTreeMap::from([
            (writer_role.clone(), id(FLASH)),
            (judge_role.clone(), alternate.clone()),
        ]));
    let continued = program("roles.md", source, partial_setup)
        .run()
        .await
        .unwrap();
    assert_eq!(continued.result.unwrap(), format!("{PRO}:alternate"));
    assert_eq!(*live_broker.calls.lock().unwrap(), [alternate]);

    // Changing the prompt from `writer` to `judge` inside the replayed prefix diverges.
    let edited = source.replace("models.get('writer')", "models.get('judge')");
    let divergent = journal
        .fork(
            parent.run_id,
            ForkPoint::AfterSection {
                section: "Draft".into(),
                task_id: None,
                occurrence: 1,
            },
            None,
        )
        .unwrap();
    let err = program(
        "roles.md",
        &edited,
        divergent.setup_offline(Error::unavailable(), Arc::new(FixedTimer)),
    )
    .run()
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::RecorderFailed);
    assert!(err.message.contains("replay diverged"), "{err}");
}

#[tokio::test]
async fn unanswered_custom_role_rebinds_through_declared_fallback_on_fork_handoff() {
    let source = "---\nname: fallback\ndescription: Custom role fallback on handoff\nrunvil: 0\n\
        models:\n  writer: { fallback: default }\n  judge: { fallback: writer }\n---\n\n\
        ## Review\n\n```lua\n\
        return models.infer(models.get('judge'), 'check')\n```\n";
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let alternate = ModelId::new("test", "alternate").unwrap();
    let writer_role = ModelRole::new("writer").unwrap();
    let judge_role = ModelRole::new("judge").unwrap();

    let parent_broker = SharedBroker::new(PRO, FLASH);
    let parent_setup = journal
        .start(launch())
        .setup(parent_broker, Arc::new(FixedTimer))
        .role_models(BTreeMap::from([(judge_role.clone(), id(FLASH))]));
    let parent = program("roles.md", source, parent_setup)
        .run()
        .await
        .unwrap();
    assert_eq!(parent.result.unwrap(), FLASH);

    // Cut before the Chat answer so the Engine must rebind a saved judge.
    let records = journal.stored_records(parent.run_id).unwrap();
    let cut = records
        .iter()
        .rposition(|row| row.record.payload.pointer("/Chat/Ok").is_some())
        .unwrap();

    // 1. Live broker unbinds `judge` and binds `writer` -> `alternate` (one hop).
    let one_hop_broker = SharedBroker::new(PRO, FLASH);
    let one_hop_fork = journal
        .fork(parent.run_id, ForkPoint::Record(cut), None)
        .unwrap();
    let one_hop_setup = one_hop_fork
        .setup(one_hop_broker.clone(), Arc::new(FixedTimer))
        .role_models(BTreeMap::from([(writer_role, alternate.clone())]));
    let one_hop = program("roles.md", source, one_hop_setup)
        .run()
        .await
        .unwrap();
    assert_eq!(one_hop.result.unwrap(), "alternate");
    assert_eq!(*one_hop_broker.calls.lock().unwrap(), [alternate]);
    let rows = journal.stored_records(one_hop.run_id).unwrap();
    assert_eq!(rows[..cut], records[..cut]);
    assert_eq!(
        rows[cut].answer.as_ref().unwrap()["attribution"]["role"],
        "judge"
    );

    // 2. Live broker unbinds both `judge` and `writer` -> two hops to `default` (`PRO`).
    let two_hop_broker = SharedBroker::new(PRO, FLASH);
    let two_hop_fork = journal
        .fork(parent.run_id, ForkPoint::Record(cut), None)
        .unwrap();
    let two_hop_setup = two_hop_fork
        .setup(two_hop_broker.clone(), Arc::new(FixedTimer))
        .role_models(BTreeMap::new());
    let two_hop = program("roles.md", source, two_hop_setup)
        .run()
        .await
        .unwrap();
    assert_eq!(two_hop.result.unwrap(), PRO);
    assert_eq!(*two_hop_broker.calls.lock().unwrap(), [id(PRO)]);
}

#[tokio::test]
async fn legacy_v2_manifest_and_unversioned_or_v1_models_attachment_are_rejected() {
    let source = "---\nname: legacy\ndescription: Reject legacy archive metadata\nrunvil: 0\n---\n\n\
        ## Only\n\n```lua\nreturn models.infer('hello')\n```\n";
    let capture = Capture::new();
    let journal = capture.journal();
    let setup = journal
        .start(launch())
        .setup(SharedBroker::new(PRO, FLASH), Arc::new(FixedTimer));
    let parent = program("roles.md", source, setup).run().await.unwrap();
    assert_eq!(parent.result.unwrap(), PRO);

    // 1. Downgrade the archive manifest version from 3 to 2.
    let mut v2_manifest = capture.recording();
    for batch in &mut v2_manifest.batches {
        if let Some(state) = batch.changes.state.as_mut() {
            edit_json(state, |meta| {
                meta["fields"]["version"] = json!(2);
            });
        }
    }
    assert!(matches!(
        v2_manifest
            .restore()
            .fork(parent.run_id, ForkPoint::PauseOrEnd, None),
        Err(runvil_harness_journal::JournalError::Corrupt(msg))
            if msg.contains("invalid version 3 archive manifest")
    ));

    // 2. Downgrade the `"models"` attachment to unversioned (pre-v2) and v1.
    for replacement in [None, Some(json!(1))] {
        let mut recording = capture.recording();
        let file = recording
            .batches
            .iter_mut()
            .flat_map(|b| &mut b.attachments)
            .find(|f| f.group == "models")
            .unwrap();
        let mut raw: serde_json::Value = serde_json::from_slice(&file.bytes).unwrap();
        match replacement {
            None => {
                raw.as_object_mut().unwrap().remove("version");
            }
            Some(v) => {
                raw["version"] = v;
            }
        }
        file.bytes = serde_json::to_vec(&raw).unwrap();
        assert!(matches!(
            recording
                .restore()
                .fork(parent.run_id, ForkPoint::PauseOrEnd, None),
            Err(runvil_harness_journal::JournalError::Corrupt(_))
        ));
    }
}
