//! Decisions happen inside a step, including when a refusal or an inline
//! rewrite leaves the caller with no effect to answer.

use std::collections::{BTreeSet, VecDeque};
use std::sync::Mutex;

use runvil_prompt::test_support::{PromptSource, one_section};
use runvil_types::{
    InferenceMetrics, ModelCatalog, ModelDecisions, ModelDescriptor, ThinkingEffort,
    ThinkingSupport, TokenUsage,
};

use super::fixtures::echo_tool;
use super::*;
use crate::test_support::drive;
use crate::test_support::scenario::{chat_answer, pass_through, test_model, test_model_with};

#[derive(Clone)]
struct Choice {
    task: String,
    input: Value,
    outcome: Result<Value, Error>,
}

#[derive(Default)]
struct Decisions {
    prefix: Mutex<VecDeque<Choice>>,
    recorded: Mutex<Vec<Choice>>,
}

impl Decisions {
    fn playback(&self, count: usize) -> Arc<Self> {
        let recorded = self.recorded.lock().unwrap();
        Arc::new(Self {
            prefix: Mutex::new(recorded.iter().take(count).cloned().collect()),
            ..Self::default()
        })
    }

    fn run(self: &Arc<Self>, scenario: Scenario) -> Run {
        let checks = Arc::clone(self);
        scenario
            .params(move |params| {
                let params = if checks.replaying() {
                    params.with_deferred_models()
                } else {
                    params
                };
                params.with_model_decisions(checks)
            })
            .into_run()
    }

    fn operations(&self) -> Vec<String> {
        self.recorded
            .lock()
            .unwrap()
            .iter()
            .map(|choice| choice.input["operation"].as_str().unwrap().to_owned())
            .collect()
    }

    fn replaying(&self) -> bool {
        !self.prefix.lock().unwrap().is_empty()
    }
}

impl ModelDecisions for Decisions {
    fn invalid_outcome(&self, error: &Error) {
        panic!("invalid test decision: {error}");
    }

    fn decide(
        &self,
        task: &str,
        _seq: u32,
        input: Value,
        live: &mut dyn FnMut() -> Result<Value, Error>,
    ) -> Result<Value, Error> {
        if let Some(saved) = self.prefix.lock().unwrap().pop_front() {
            if saved.task != task || saved.input != input {
                return Err(Error::from_text(
                    ErrorCode::RecorderFailed,
                    "changed decision input",
                ));
            }
            return saved.outcome;
        }
        let outcome = live();
        self.recorded.lock().unwrap().push(Choice {
            task: task.to_owned(),
            input,
            outcome: outcome.clone(),
        });
        outcome
    }
}

fn small() -> ModelDescriptor {
    test_model_with("yesterday", 4096, ThinkingSupport::Never)
}

#[test]
fn recorded_details_keep_the_original_payload_and_replay_skips_live_work() {
    use runvil_engine_types::emitter::{Emitter, EventSink};
    use runvil_engine_types::model_checks::ModelChecks;

    let history = Arc::new(Decisions::default());
    let emitter = Arc::new(Emitter::root(EventSink::default(), false));
    let checks = ModelChecks::new(history.clone(), emitter.clone(), false);
    let content = "recorded detail".repeat(2048);
    let original = content.as_ptr();
    let details = Value::Array(vec![Value::String(content)]);
    let result = checks.decide("check", None, || Ok(details), || Ok(7_u32));
    assert_eq!(result.unwrap(), 7);
    let replay = {
        let records = history.recorded.lock().unwrap();
        let saved = &records[0].input["details"];
        assert_eq!(saved[0].as_str().unwrap().as_ptr(), original);
        saved.clone()
    };
    let checks = ModelChecks::new(history.playback(1), emitter, true);
    let answer: u32 = checks
        .decide(
            "check",
            None,
            || Ok(replay),
            || panic!("unexpected live check"),
        )
        .unwrap();
    assert_eq!(answer, 7);
}

#[test]
fn anonymous_fanout_handles_retain_choices_and_requirements_until_rebound() {
    let source = PromptSource::new()
        .front("models: { fast: { thinking: true, min_context: 8192 } }")
        .section(
            "Main",
            "local r = tasks.fanout('Worker', {'a','b'})\nreturn r[1].text .. r[2].text",
        )
        .section(
            "### Worker",
            r"
            local h = models.get('fast', { effort = 'highest', max_tokens = 256 })
            local current = models.use(h, {temperature = 0.25})
            assert(current.name == 'fast' and current.max_tokens == 256)
            if #models.available() == 1 then
                assert(current.model_id == 'yesterday' and current.provider == 'then')
                assert(current.context == 131072)
                assert(current.effort == 'high' and current.thinking)
            end
            return models.infer(item)
        ",
        )
        .build();
    let old = test_model("yesterday")
        .with_provider("then")
        .with_effort_levels(vec!["low".into(), "high".into()]);
    let catalog = ModelCatalog::new([old.clone()]).unwrap();
    let recording = Arc::new(Decisions::default());
    let run = recording.run(
        Scenario::new(&source)
            .current_model(old)
            .params(move |params| params.with_catalog(catalog)),
    );
    let (result, _) = drive(run, |_, _| chat_answer(&text("ok")));
    assert_eq!(result.unwrap(), "okok");
    {
        let choices = recording.recorded.lock().unwrap();
        let tasks = choices
            .iter()
            .map(|item| item.task.as_str())
            .collect::<BTreeSet<_>>();
        assert_eq!(tasks.len(), 2);
        assert!(!tasks.contains("0"));
        for choice in choices.iter().filter(|choice| {
            matches!(
                choice.input["operation"].as_str(),
                Some("models.get" | "models.use" | "infer")
            )
        }) {
            assert_eq!(choice.input["role"], "fast");
            assert!(!choice.input.to_string().contains("yesterday"));
            assert!(
                !choice
                    .outcome
                    .as_ref()
                    .unwrap()
                    .to_string()
                    .contains("yesterday")
            );
        }
    }
    let playback = recording.playback(usize::MAX);
    let (result, _) = drive(playback.run(Scenario::new(source)), |_, effect| {
        let Effect::Chat { binding, .. } = effect else {
            panic!("expected inference")
        };
        assert!(binding.deployment().is_none());
        assert_eq!(binding.required_thinking(), Some(true));
        assert_eq!(binding.minimum_context(), NonZeroU32::new(8192));
        assert_eq!(binding.invocation().effort, Some(ThinkingEffort::Highest));
        assert_eq!(
            binding.rebind(small()).unwrap_err().code,
            ErrorCode::RequirementsUnmet
        );
        assert!(
            binding
                .rebind(test_model_with("today", 8192, ThinkingSupport::Never))
                .is_err()
        );
        let replacement = test_model("today").with_effort_levels(vec!["deep".into()]);
        assert!(
            binding
                .rebind(replacement.clone().with_max_output(NonZeroU32::new(128)))
                .is_err()
        );
        let rebound = binding.rebind(replacement).unwrap();
        assert_eq!(rebound.invocation(), binding.invocation());
        assert_eq!(
            rebound.effective_options(false).unwrap().effort,
            Some("deep".into())
        );
        chat_answer(&text("ok"))
    });
    assert_eq!(result.unwrap(), "okok");
    assert!(!playback.replaying());
    assert!(playback.operations().is_empty());
}

#[test]
fn caught_refusals_keep_the_previous_selection_and_render_precedes_chat() {
    let source = one_section(
        r"
        local ok, e = pcall(models.get, 'fast', { effort = 'high' })
        assert(not ok and e.reason == 'unsupported_setting')
        local selected, reason = pcall(models.use, 'fast', { max_tokens = 4096 })
        assert(not selected and reason.reason == 'invalid_value')
        assert(models.current().name == 'default')
        tools.offer('tools/echo')
        messages:user('go')
        models.loop()
        return messages[#messages].content
    ",
    );
    let run = |checks: &Arc<Decisions>, model| {
        let run = checks.run(
            Scenario::new(&source)
                .current_model(model)
                .offer("echo", echo_tool()),
        );
        let (result, _) = drive(run, |_, effect| match effect {
            Effect::Render { .. } => pass_through(effect),
            Effect::Chat { binding, .. } => {
                assert_eq!(binding.alias(), "default");
                chat_answer(&text("ok"))
            }
            other => panic!("unexpected effect {other:?}"),
        });
        assert_eq!(result.unwrap(), "ok");
    };
    let recording = Arc::new(Decisions::default());
    run(&recording, small());
    assert_eq!(
        recording.operations(),
        [
            "models.get",
            "models.use",
            "models.current",
            "render",
            "chat"
        ]
    );
    let playback = recording.playback(usize::MAX);
    run(
        &playback,
        test_model("today").with_effort_levels(vec!["high".into()]),
    );
    assert!(!playback.replaying());
    assert!(playback.operations().is_empty());
}

#[test]
fn current_requirements_apply_to_new_work_not_the_saved_round() {
    let source = PromptSource::new()
        .front("prompts: [review.md]\nmodels: { fast: { thinking: true } }")
        .section(
            "Main",
            r"
            models.use('fast', {effort='highest'})
            local first = models.infer('first')
            return first .. models.infer('second')
        ",
        )
        .build();
    let linked = PromptSource::new()
        .front("models: { fast: { min_context: 8192 } }")
        .section("Review", "return 'reviewed'")
        .build();
    let scenario = |model| {
        Scenario::new(&source)
            .prompt("review.md", &linked)
            .current_model(model)
    };
    let recording = Arc::new(Decisions::default());
    let initial = test_model("yesterday").with_effort_levels(vec!["high".into()]);
    let (result, _) = drive(recording.run(scenario(initial)), |_, _| {
        chat_answer(&text("ok"))
    });
    assert_eq!(result.unwrap(), "okok");
    let playback = recording.playback(2);
    let mut requests = 0;
    let (result, _) = drive(playback.run(scenario(small())), |_, effect| {
        let Effect::Chat {
            binding, messages, ..
        } = effect
        else {
            panic!("expected chat")
        };
        assert_eq!(messages[0].content(), "first");
        assert_eq!(binding.minimum_context(), NonZeroU32::new(8192));
        requests += 1;
        chat_answer(&text("ok"))
    });
    assert_eq!(requests, 1);
    assert!(result.is_err());
    assert_eq!(playback.operations(), ["infer"]);
    let recorded = playback.recorded.lock().unwrap();
    assert_eq!(
        recorded[0].outcome.as_ref().unwrap_err().code,
        ErrorCode::RequirementsUnmet
    );
}

#[test]
fn changing_a_role_or_requested_option_stops_before_inference() {
    let source = one_section("return models.infer(models.get('fast', {max_tokens=32}), 'ask')");
    let recording = Arc::new(Decisions::default());
    let run = recording.run(Scenario::new(&source).current_model(small()));
    let (result, _) = drive(run, |_, _| chat_answer(&text("ok")));
    assert_eq!(result.unwrap(), "ok");
    for changed in [source.replace("fast", "small"), source.replace("32", "33")] {
        let run = recording.playback(usize::MAX).run(Scenario::new(changed));
        let (result, _) = drive(run, |_, _| panic!("changed selection reached dispatch"));
        assert!(
            result
                .unwrap_err()
                .message
                .contains("changed decision input")
        );
    }
}

#[test]
fn inline_pruning_replays_the_same_edits_and_checks_metadata_before_applying_them() {
    for operation in ["models.compact()", "models.loop()"] {
        let source = one_section(&format!(
            "
            messages:user(string.rep('d', 16000), {{ compact = 'discard', note = 'original' }})
            messages:user('q1')
            messages:assistant('a1')
            messages:user('q2')
            messages:assistant('a2')
            messages:user('q3')
            {operation}
            return messages[1].content
        "
        ));
        let run = |checks: &Arc<Decisions>, model| {
            let mut sent = 0;
            let run = checks.run(Scenario::new(&source).current_model(model));
            let (result, _) = drive(run, |_, effect| {
                let Effect::Chat { messages, .. } = effect else {
                    panic!("expected chat")
                };
                assert_eq!(messages[0].content(), "q1");
                sent += 1;
                chat_answer(&text("done"))
            });
            assert_eq!(result.unwrap(), "q1");
            assert_eq!(sent, usize::from(operation == "models.loop()"));
        };
        let recording = Arc::new(Decisions::default());
        run(&recording, small());
        assert!(recording.operations().iter().any(|name| name == "compact"));
        let playback = recording.playback(usize::MAX);
        run(&playback, test_model("today"));
        assert!(!playback.replaying());
        assert!(playback.operations().is_empty());
        let changed = Scenario::new(source.replace("original", "changed")).current_model(small());
        let (result, _) = drive(recording.playback(usize::MAX).run(changed), |_, _| {
            panic!("changed input reached dispatch")
        });
        assert!(
            result
                .unwrap_err()
                .message
                .contains("changed decision input")
        );
    }
}

#[test]
fn live_round_in_the_same_loop_uses_todays_window_and_ignores_replayed_usage() {
    let source = one_section(
        r"
        tools.offer(tools.adhoc({name='check', description='Check'}, function() return 'ok' end))
        messages:user(string.rep('d', 16000), {compact='discard'})
        messages:user('go')
        models.loop()
        return messages[1].content
    ",
    );
    let run = |checks: &Arc<Decisions>, model| {
        let mut turns = 0;
        let run = checks.run(Scenario::new(&source).current_model(model));
        let (result, _) = drive(run, |_, _| {
            turns += 1;
            if turns == 1 {
                let mut answer = chat_answer(&calls(&[("one", "check", "{}")]));
                let EffectAnswer::Chat(Ok((reply, _))) = &mut answer else {
                    panic!("tool call")
                };
                reply.metrics =
                    Some(InferenceMetrics::new().with_usage(Some(TokenUsage::new(5, 5, 10))));
                answer
            } else {
                chat_answer(&text("done"))
            }
        });
        assert_eq!(turns, 2);
        result.unwrap()
    };
    let recording = Arc::new(Decisions::default());
    assert_eq!(run(&recording, test_model("large")), "d".repeat(16_000));
    assert_eq!(recording.operations(), ["chat", "sys.model", "chat"]);
    let continuation = recording.playback(1);
    assert_eq!(run(&continuation, small()), "go");
    assert_eq!(
        continuation.operations(),
        ["sys.model", "chat", "compact", "chat"]
    );
}

#[test]
fn replay_uses_the_saved_summary_prompt_even_when_a_new_model_would_skip_it() {
    let source = one_section(
        r"
        messages:user(string.rep('x', 9600))
        messages:assistant('a1')
        messages:user('q2')
        messages:assistant('a2')
        messages:user(string.rep('y', 3200))
        models.loop()
        return messages[1].content
    ",
    );
    let run = |checks: &Arc<Decisions>, scenario| {
        let mut requests = Vec::new();
        let (result, _) = drive(checks.run(scenario), |_, effect| {
            let Effect::Chat { messages, .. } = effect else {
                panic!("expected chat")
            };
            requests.push(messages.clone());
            chat_answer(&text("short"))
        });
        assert_eq!(
            result.unwrap(),
            "Summary of the earlier conversation: short"
        );
        assert_eq!(requests.len(), 2);
        assert!(
            requests[0][0]
                .content()
                .starts_with("Summarize this conversation:")
        );
        requests
    };
    let recording = Arc::new(Decisions::default());
    let requests = run(&recording, Scenario::new(&source).current_model(small()));
    assert_eq!(recording.operations(), ["chat", "compact", "infer", "chat"]);
    for scenario in [Scenario::new(&source), Scenario::new(&source).bound()] {
        let playback = recording.playback(usize::MAX);
        assert_eq!(run(&playback, scenario), requests);
        assert!(!playback.replaying());
        assert!(playback.operations().is_empty());
    }
}

#[test]
fn undecodable_decision_stops_pcall_and_leaves_sibling_handle_clear() {
    use runvil_engine_types::cancel::CancelHandle;

    #[derive(Default)]
    struct Corrupt(Mutex<Vec<String>>);

    impl ModelDecisions for Corrupt {
        fn invalid_outcome(&self, error: &Error) {
            self.0.lock().unwrap().push(error.to_string());
        }

        fn decide(
            &self,
            _task: &str,
            _seq: u32,
            _input: Value,
            _live: &mut dyn FnMut() -> Result<Value, Error>,
        ) -> Result<Value, Error> {
            Ok(json!({"unexpected": "shape"}))
        }
    }

    let source = one_section(
        r"
        local ok, err = pcall(models.use, 'default', { temperature = 0.5 })
        store.write('after.md', tostring(ok) .. ':' .. tostring(err))
        return 'escaped'
    ",
    );
    let parent = CancelHandle::new();
    let corrupt = Arc::new(Corrupt::default());
    let run = Scenario::new(&source)
        .params({
            let corrupt = Arc::clone(&corrupt);
            let parent = parent.clone();
            move |params| {
                params
                    .with_cancel(parent)
                    .with_deferred_models()
                    .with_model_decisions(corrupt)
            }
        })
        .into_run();
    let mut effects_seen = 0;
    let (result, _) = drive(run, |_, _| {
        effects_seen += 1;
        unreachable!("corrupt decision must stop before subsequent effects")
    });
    assert!(result.expect_err("corrupt replay stops run").is_canceled());
    assert_eq!(effects_seen, 0);
    assert_eq!(corrupt.0.lock().unwrap().len(), 1);
    assert!(!parent.is_canceled(), "parent and sibling runs stay clear");
}

#[test]
fn deferred_chat_answer_supplies_dispatch_model_for_subsequent_tool_call() {
    let source = one_section(
        r"
        tools.offer('tools/echo')
        messages:user('go')
        models.loop()
        return messages[#messages].content
    ",
    );
    let dispatched = test_model("actual-a").with_provider("provider-a");
    let mut saw_tool_model = None;
    let mut turn = 0;
    let run = Scenario::new(&source)
        .tool(echo_tool())
        .params(|params| params.with_deferred_models())
        .into_run();
    let (result, _) = drive(run, |_, effect| match effect {
        Effect::Render { .. } => pass_through(effect),
        Effect::Chat { binding, .. } => {
            assert!(binding.deployment().is_none());
            turn += 1;
            let reply = if turn == 1 {
                calls(&[("c1", "tools_echo", r#"{"value":"hi"}"#)]).answer()
            } else {
                text("done").answer()
            };
            EffectAnswer::Chat(reply.map(|r| (Box::new(r), Box::new(dispatched.clone()))))
        }
        Effect::ToolCall { model, origin, .. } => {
            saw_tool_model = Some((model.clone(), origin.model().map(str::to_owned)));
            EffectAnswer::ToolCall(Ok(ToolOutput::trusted("ok")))
        }
        other => panic!("unexpected effect {other:?}"),
    });
    assert_eq!(result.unwrap(), "done");
    assert_eq!(
        saw_tool_model,
        Some((Some(dispatched), Some("actual-a".to_owned())))
    );
}
