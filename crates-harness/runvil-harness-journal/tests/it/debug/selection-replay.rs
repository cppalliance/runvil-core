//! A saved decision belongs to its task even if the current model would decide differently.

use runvil_context::OfflineBroker;

use super::*;
use crate::common::Capture;
use crate::fixture::edit_json;

#[derive(Default)]
struct SmallBroker {
    calls: AtomicUsize,
}

impl InferenceBroker for SmallBroker {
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
        .role_models(BTreeMap::from([(ModelRole::Fast, id(FLASH))]));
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
                    (ModelRole::Default, id(PRO)),
                    (ModelRole::Fast, id(PRO)),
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
    let source = "---\nname: roles\ndescription: Read fast\nrunvil: 0\n---\n\n\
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
                (ModelRole::Strong, id("unavailable")),
                (ModelRole::Fast, id(FLASH)),
            ]));
        let report = program("roles.md", source, setup).run().await.unwrap();
        assert_eq!(report.result.unwrap(), PRO);
        assert_eq!(current.catalogs.load(Ordering::SeqCst), 1);
        assert!(current.calls.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_prompt_cannot_catch_a_corrupt_recorded_decision() {
    let source = "---\nname: roles\ndescription: Ignore both outcomes\nrunvil: 0\n---\n\n\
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
    let source = "---\nname: roles\ndescription: Explicit unavailable role\nrunvil: 0\n---\n\n\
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
        .role_models(BTreeMap::from([(ModelRole::Fast, id("missing"))]));
    let report = program("roles.md", source, setup).run().await.unwrap();
    assert_eq!(
        report.result.unwrap_err().code,
        ErrorCode::RequirementsUnmet
    );
}

struct SingleCatalog(ModelDescriptor);

impl InferenceBroker for SingleCatalog {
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
    let source = "---\nname: roles\ndescription: Fall back to default\nrunvil: 0\n---\n\n\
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
    let source = "---\nname: roles\ndescription: Parallel replies\nrunvil: 0\n---\n\n\
        ## Draft\n\n```lua\n\
        local r = tasks.fanout('../Worker', {'a', 'b'})\n\
        return r[1].text .. ':' .. r[2].text\n```\n\n\
        ## Worker\n\n```lua\nreturn models.infer(models.get('fast'), item)\n```\n";
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let mut old = SharedBroker::new(PRO, FLASH);
    Arc::get_mut(&mut old).unwrap().yield_first = true;
    let setup = journal
        .start(launch())
        .setup(old.clone(), Arc::new(FixedTimer));
    let parent = program("roles.md", source, setup).run().await.unwrap();
    assert_eq!(parent.result.unwrap(), format!("{FLASH}:{FLASH}"));
    assert_eq!(*old.calls.lock().unwrap(), [id(FLASH), id(FLASH)]);

    // Both arms have asked. Keep the second request's answer.
    let records = journal.records(parent.run_id).unwrap();
    let chats: Vec<_> = records
        .iter()
        .enumerate()
        .filter(|(_, record)| record.payload.get("Chat").is_some())
        .collect();
    let [(_, left), (_, right), (_, first), (cut, pending)] = chats[..] else {
        panic!("expected two requests and two answers");
    };
    assert_eq!(left.kind, RecordKind::Effect);
    assert_eq!(right.kind, RecordKind::Effect);
    assert_eq!(first.kind, RecordKind::Answer);
    assert_eq!(pending.kind, RecordKind::Answer);
    assert_eq!(first.effect_id, right.effect_id);
    assert_eq!(pending.effect_id, left.effect_id);
    let expected = format!("{PRO}:{FLASH}");

    let fork = journal
        .fork(parent.run_id, ForkPoint::Record(cut), None)
        .unwrap();
    let current = SharedBroker::new(FLASH, PRO);
    let setup = fork.setup(current.clone(), Arc::new(FixedTimer));
    let child = program("roles.md", source, setup).run().await.unwrap();
    assert_eq!(*current.calls.lock().unwrap(), [id(PRO)]);
    assert_eq!(child.result.unwrap(), expected);
    let copied = journal.records(child.run_id).unwrap();
    assert_eq!(copied[..cut], records[..cut]);
    let usage = journal.usage_report(child.run_id, None, None).unwrap();
    assert_eq!((usage.replayed_calls, usage.live_calls), (1, 1));
}

#[derive(Default)]
struct ReplacementBroker {
    calls: AtomicUsize,
    fail: bool,
}

impl InferenceBroker for ReplacementBroker {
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
        json!({"provider": "gemini", "requested_model": FLASH, "status": "answered"})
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
                json!({"provider": "provider-b", "requested_model": PRO, "status": "failed"})
            );
        } else {
            assert_eq!(child.result.unwrap(), format!("{FLASH}:new reply"));
            assert_eq!(detail["Ok"]["model"], PRO);
            assert_eq!(
                detail["attribution"],
                json!({"provider": "provider-b", "requested_model": PRO,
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
