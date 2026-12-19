//! The `log` global: event correlation and order across chunks and Engine
//! operations, its argument and budget checks, and its effect-free null
//! observer.

use super::*;

#[test]
fn logs_are_correlated_and_ordered_across_chunks() {
    let recorder = Recorder::default();
    let vm = TestVm::new()
        .tools(fixture_set(&[("search", "search the web")]))
        .emitter(recorder.emitter())
        .section("Gather")
        .build();
    run_scalar(
        &vm,
        &program("log('prologue checkpoint')"),
        recorder.emitter(),
        "Gather",
    )
    .expect("first chunk log must succeed");
    run_scalar(
        &vm,
        &program("log('epilog checkpoint')"),
        recorder.emitter(),
        "Gather",
    )
    .expect("second chunk log must succeed");
    vm.teardown();

    assert_eq!(
        recorder.observations(),
        [
            ("Gather".to_owned(), boundary::LUA_CHUNK_STARTED,),
            (
                "Gather".to_owned(),
                Observation::Lua("prologue checkpoint".to_owned()),
            ),
            ("Gather".to_owned(), boundary::LUA_CHUNK_SUCCEEDED,),
            ("Gather".to_owned(), boundary::LUA_CHUNK_STARTED,),
            (
                "Gather".to_owned(),
                Observation::Lua("epilog checkpoint".to_owned()),
            ),
            ("Gather".to_owned(), boundary::LUA_CHUNK_SUCCEEDED,),
            ("Gather".to_owned(), boundary::LUA_TEARDOWN_STARTED,),
            ("Gather".to_owned(), boundary::LUA_TEARDOWN_SUCCEEDED,),
        ]
    );
}

#[test]
fn a_blocks_logs_are_reported_on_each_side_of_the_store_call_that_suspends_it() {
    // `log` reports when it is called: the log ahead of a store call is out
    // by the time the block suspends on the call, and the log behind it
    // follows the answer. The executor reports the store operation itself,
    // when it applies the answer, so that report lands between the two.
    let logged = |message: &str| ("Store".to_owned(), Observation::Lua(message.to_owned()));
    let recorder = Recorder::default();
    let vm = TestVm::new()
        .emitter(recorder.emitter())
        .section("Store")
        .shims()
        .build();
    let program = block(
        "log('before write')\n\
         store.write('state.txt', 'value')\n\
         log('after write')",
    );
    let CoroStep::Yielded(thread, values) =
        vm.start_block_coro(&program).expect("the block starts")
    else {
        panic!("the block must suspend on its store call");
    };
    assert!(
        matches!(
            vm.request_from_yield(&values),
            YieldParse::Request(Request::Store {
                op: VfsOp::Write { .. }
            })
        ),
        "the block suspends on the store write"
    );
    assert_eq!(
        recorder.observations(),
        [logged("before write")],
        "the log ahead of the store call is reported before the call is answered"
    );

    let step = vm
        .resume_block_coro_answer(&program, &thread, Ok(Answer::Store(VfsOutcome::Unit)))
        .expect("the answered block runs to its end");
    assert!(
        matches!(step, CoroStep::Done(LuaBlockResult::RanOff)),
        "the block runs off its end: {step:?}"
    );
    assert_eq!(
        recorder.observations(),
        [logged("before write"), logged("after write")],
        "the block's own reports are its two logs, in order"
    );
}

#[test]
fn log_accepts_exactly_one_utf8_string() {
    let invalid = [
        ("log()", "log expects exactly one argument"),
        ("log('one', 'two')", "log expects exactly one argument"),
        ("log(42)", "log message must be a UTF-8 string"),
        (
            "log(string.char(255))",
            "log message must be a UTF-8 string",
        ),
    ];
    for (source, expected) in invalid {
        let recorder = Recorder::default();
        let observer = recorder.emitter().clone();
        let error = run_chunk(
            source,
            &json!({}),
            &json!({}),
            &fresh_access(),
            &observer,
            "Validation",
        )
        .expect_err("invalid log input must fail");
        assert!(
            error.to_string().contains(expected),
            "wrong validation error for {source:?}: {error}"
        );
        assert!(
            recorder.observations().is_empty(),
            "invalid log input must emit no report"
        );
    }
}

#[test]
fn log_accepts_multiline_long_and_many_messages_without_quota() {
    let recorder = Recorder::default();
    let vm = TestVm::new()
        .emitter(recorder.emitter())
        .section("Logs")
        .build();
    let long = "é".repeat(500);
    let source = format!(
        "log('line 1\\nline 2\\tindented')\n\
         log({})\n\
         for i = 1, 1500 do log('tick ' .. i) end",
        serde_json::to_string(&long).expect("test string serializes")
    );
    run_scalar(&vm, &program(&source), recorder.emitter(), "Logs")
        .expect("multiline, long, and >1024 log calls must succeed without LuaQuota");
    let logs: Vec<String> = recorder
        .observations()
        .into_iter()
        .filter_map(|(_, obs)| match obs {
            Observation::Lua(text) => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(logs.len(), 1502);
    assert_eq!(logs[0], "line 1\nline 2\tindented");
    assert_eq!(logs[1], long);
    assert_eq!(logs[1501], "tick 1500");
    vm.teardown();
}

#[test]
fn logging_does_not_change_results_or_store_effects_with_null_observer() {
    let source = "log('checkpoint')\n\
                      var.answer = args.text\n\
                      store.write('answer.txt', args.text)\n\
                      return var.answer";
    let args = json!({ "text": "same" });
    let recorded_access = fresh_access();
    let recorded_store = store_view(&recorded_access);
    let recorder = Recorder::default();
    let observer = recorder.emitter().clone();
    let observed_outcome = run_chunk(
        source,
        &args,
        &json!({}),
        &recorded_access,
        &observer,
        "Equivalence",
    )
    .expect("recorded execution must succeed");
    let null_access = fresh_access();
    let null_store = store_view(&null_access);
    let silent = run_chunk(
        source,
        &args,
        &json!({}),
        &null_access,
        &null_emitter(),
        "Equivalence",
    )
    .expect("silent execution must succeed");

    assert_eq!(observed_outcome.returned, silent.returned);
    assert_eq!(observed_outcome.var, silent.var);
    assert_eq!(
        recorded_store
            .read_string("answer.txt")
            .expect("recorded write must persist"),
        null_store
            .read_string("answer.txt")
            .expect("silent write must persist")
    );
}

#[test]
fn installed_log_persists_across_chunks() {
    // `log` is installed once per section by `install_engine_globals`, so a saved
    // reference stays live for every later chunk in the same VM.
    let recorder = Recorder::default();
    let vm = TestVm::new().emitter(recorder.emitter()).build();
    run_scalar(
        &vm,
        &program("saved_log = log; log('first chunk')"),
        recorder.emitter(),
        "Section",
    )
    .expect("first chunk log must succeed");
    run_scalar(
        &vm,
        &program("saved_log('retained call')"),
        recorder.emitter(),
        "Section",
    )
    .expect("a retained log reference stays live for the section's lifecycle");
    vm.teardown();

    let details = recorder
        .observations()
        .into_iter()
        .map(|(_, observation)| observation.to_string())
        .collect::<Vec<_>>();
    assert!(details.contains(&"Lua: first chunk".to_owned()));
    assert!(details.contains(&"Lua: retained call".to_owned()));
}

#[test]
fn concurrent_logs_keep_their_sections_and_local_order() {
    let recorder = Arc::new(Recorder::default());
    let mut workers = Vec::new();
    for section in ["Concurrent-a", "Concurrent-b"] {
        let recorder = Arc::clone(&recorder);
        workers.push(std::thread::spawn(move || {
            let observer = recorder.emitter().clone();
            run_chunk(
                "log('first'); log('second')",
                &json!({}),
                &json!({}),
                &fresh_access(),
                &observer,
                section,
            )
            .expect("concurrent log run must succeed");
        }));
    }
    for worker in workers {
        worker.join().expect("logging worker must finish");
    }

    let records = recorder.observations();
    for section in ["Concurrent-a", "Concurrent-b"] {
        assert_eq!(
            records
                .iter()
                .filter(|(actual, _)| actual == section)
                .map(|(_, observation)| observation.to_string())
                .collect::<Vec<_>>(),
            ["Lua: first", "Lua: second"]
        );
    }
}
