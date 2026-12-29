//! The `Shell` tool through the Plugin's entry point: what a command
//! answers, what a call leaves for the next, the time limit, the output
//! cap, and the arguments a call may pass.

use runvil_plugin_sdk::testing::{Decision, Files};
use runvil_plugin_sdk::{Caller, FileError, FileErrorKind, PermissionRequest, ToolErrorKind};
use serde_json::json;

use super::{OUTPUT_CAP, middle_cut, quoted};
use crate::fixture::{PACK, answer, loaded, over, run, shell, shell_as, stepped};

#[test]
fn denial_precedes_even_the_directory_lookup_for_both_callers() {
    let loaded = loaded();
    let pack = over(&loaded, Files::new().dir("/work"));
    for caller in [Caller::Model, Caller::Script] {
        let args = json!({
            "command": "echo changed > note",
            "working_directory": "/work",
            "block_until_ms": 750,
        });
        let mut call = pack
            .start("shell", &args.to_string())
            .with_caller(caller)
            .with_approval(|request| {
                assert_eq!(
                    *request,
                    PermissionRequest::new("shell.run", "/work")
                        .detail("Command", "echo changed > note")
                        .detail("Time limit (ms)", "750")
                );
                Decision::Deny
            });
        let (pending, result) = stepped(&mut call);
        assert_eq!(pending, 1, "only the permission request can suspend");
        let error = result.expect_err("denial is a tool error");
        assert_eq!(error.kind(), ToolErrorKind::Other);
        assert_eq!(error.message(), "permission denied");
        assert_eq!(*pack.files(), Files::new().dir("/work"));
    }
}

#[test]
fn approval_runs_the_reviewed_command_once_under_the_file_policy() {
    let loaded = loaded();
    let denied = FileError::new(FileErrorKind::Denied, "private");
    let pack = over(&loaded, Files::new().dir("/a b").fails("/secret", denied));
    let command = "echo 'once' >> note\ncat note /secret";
    let args = json!({
        "command": command,
        "working_directory": "/a b",
        "description": "ignored",
        "block_until_ms": 90_000,
    });
    let (send, requests) = std::sync::mpsc::channel();
    let output = pack
        .start("shell", &args.to_string())
        .with_approval(move |request| {
            send.send(request.clone()).expect("record the request");
            Decision::AllowOnce
        })
        .with_output(|_| panic!("Shell only returns final output"))
        .run()
        .expect("the call follows the contract")
        .expect("the command finishes");
    assert_eq!(
        requests.try_iter().collect::<Vec<_>>(),
        [PermissionRequest::new("shell.run", "/a b")
            .detail("Command", command)
            .detail("Time limit (ms)", "30000")]
    );
    assert_eq!(output.text(), answer(1, "once\ncat: /secret: private\n"));
}

#[test]
fn review_follows_validation_and_uses_the_shell_defaults() {
    let loaded = loaded();
    let pack = loaded.new_pack(PACK).expect("the Pack instance is made");
    let error = pack
        .start("shell", r#"{"command":"pwd","block_until_ms":0}"#)
        .with_caller(Caller::Script)
        .with_approval(|_| panic!("invalid arguments must not reach review"))
        .run()
        .expect("the call follows the contract")
        .expect_err("zero is invalid");
    assert_eq!(error.kind(), ToolErrorKind::InvalidArguments);
    let mut call = pack
        .start("shell", r#"{"command":"pwd"}"#)
        .with_approval(|request| {
            assert_eq!(
                *request,
                PermissionRequest::new("shell.run", "/")
                    .detail("Command", "pwd")
                    .detail("Time limit (ms)", "30000")
            );
            Decision::AllowOnce
        });
    let (pending, result) = stepped(&mut call);
    assert_eq!(pending, 1);
    assert_eq!(result.expect("pwd finishes").text(), answer(0, "/\n"));
}

#[test]
fn relative_working_directory_normalizes_against_root_before_review() {
    let loaded = loaded();
    let pack = over(&loaded, Files::new().dir("/work/sub"));
    for (raw, expected) in [
        ("work/sub", "/work/sub"),
        ("./work/../work/sub", "/work/sub"),
        ("", "/"),
    ] {
        let args = json!({ "command": "pwd", "working_directory": raw });
        let output = pack
            .start("shell", &args.to_string())
            .with_approval(move |request| {
                assert_eq!(
                    *request,
                    PermissionRequest::new("shell.run", expected)
                        .detail("Command", "pwd")
                        .detail("Time limit (ms)", "30000")
                );
                Decision::AllowOnce
            })
            .run()
            .expect("the call follows the contract")
            .expect("pwd finishes");
        assert_eq!(output.text(), answer(0, &format!("{expected}\n")));
    }
}

#[test]
fn a_command_answers_its_exit_code_and_its_output() {
    let loaded = loaded();
    let pack = loaded.new_pack(PACK).expect("the Pack instance is made");
    assert_eq!(run(&pack, "echo hello"), answer(0, "hello\n"));
    assert_eq!(run(&pack, "printf 'no newline'"), answer(0, "no newline\n"));
    assert_eq!(run(&pack, "true"), answer(0, ""));
}

#[test]
fn a_command_that_fails_is_an_output_with_its_exit_code() {
    let loaded = loaded();
    let pack = loaded.new_pack(PACK).expect("the Pack instance is made");
    assert_eq!(run(&pack, "false"), answer(1, ""));
    assert_eq!(run(&pack, "exit 7"), answer(7, ""));
}

#[test]
fn standard_error_follows_standard_output_in_the_one_block() {
    let loaded = loaded();
    let pack = loaded.new_pack(PACK).expect("the Pack instance is made");
    assert_eq!(
        run(&pack, "echo to-error >&2; echo to-output"),
        answer(0, "to-output\nto-error\n")
    );
}

#[test]
fn what_a_script_passes_between_commands_needs_no_file() {
    let loaded = loaded();
    let pack = loaded.new_pack(PACK).expect("the Pack instance is made");
    assert_eq!(
        run(&pack, "printf 'b\\na\\n' | sort | head -n 1"),
        answer(0, "a\n")
    );
    assert_eq!(run(&pack, "echo \"$(echo inner)\""), answer(0, "inner\n"));
    assert_eq!(
        run(&pack, "cat <(echo substituted)"),
        answer(0, "substituted\n")
    );
    assert_eq!(run(&pack, "echo quiet > /dev/null"), answer(0, ""));
    assert_eq!(
        run(&pack, "cat <<EOF\nfrom a here-document\nEOF"),
        answer(0, "from a here-document\n")
    );
    assert_eq!(
        run(&pack, "echo '{\"name\":\"runvil\"}' | jq -r .name"),
        answer(0, "runvil\n")
    );
}

#[test]
fn a_variable_or_a_function_from_one_call_is_gone_in_the_next() {
    let loaded = loaded();
    let pack = loaded.new_pack(PACK).expect("the Pack instance is made");
    assert_eq!(
        run(
            &pack,
            "kept=5; export shown=6; say_hello() { echo \"hello $1\"; }; say_hello \"$kept $shown\""
        ),
        answer(0, "hello 5 6\n")
    );
    assert_eq!(
        run(&pack, "echo \"[$kept] [$shown]\""),
        answer(0, "[] []\n")
    );
    assert_eq!(
        run(&pack, "say_hello run"),
        answer(127, "bash: line 1: say_hello: command not found\n")
    );
}

#[test]
fn a_command_past_its_time_limit_is_stopped_and_the_call_fails_with_the_limit() {
    let loaded = loaded();
    let pack = loaded.new_pack(PACK).expect("the Pack instance is made");
    let stopped = shell_as(
        &pack,
        Caller::Script,
        &json!({ "command": "sleep 20", "block_until_ms": 50 }),
    )
    .expect_err("the command runs past its limit");
    assert_eq!(stopped.kind(), ToolErrorKind::Backend);
    assert_eq!(
        stopped.message(),
        "Shell: the command was stopped at its time limit of 50 ms, before it finished."
    );
    assert_eq!(run(&pack, "echo after"), answer(0, "after\n"));
}

#[test]
fn a_time_limit_over_the_ceiling_is_lowered_to_it() {
    let loaded = loaded();
    let pack = loaded.new_pack(PACK).expect("the Pack instance is made");
    let output = shell(
        &pack,
        &json!({ "command": "echo done", "block_until_ms": 86_400_000_u64 }),
    )
    .expect("the command finishes");
    assert_eq!(output.text(), answer(0, "done\n"));
}

#[test]
fn a_command_that_does_not_parse_fails_with_the_shells_reason() {
    let loaded = loaded();
    let pack = loaded.new_pack(PACK).expect("the Pack instance is made");
    let error = shell_as(
        &pack,
        Caller::Script,
        &json!({ "command": "if true; then" }),
    )
    .expect_err("the command does not parse");
    assert_eq!(error.kind(), ToolErrorKind::Backend);
    assert_eq!(
        error.message(),
        "Shell: the shell did not finish the command: parse error at line 2, column 1: syntax \
         error: unexpected end of file"
    );
    assert_eq!(run(&pack, "echo after"), answer(0, "after\n"));
}

#[test]
fn a_command_the_shell_does_not_have_is_an_output_that_says_so() {
    let loaded = loaded();
    let pack = loaded.new_pack(PACK).expect("the Pack instance is made");
    assert_eq!(
        run(&pack, "git status"),
        answer(127, "bash: line 1: git: command not found\n")
    );
}

#[test]
fn a_command_that_loops_without_end_is_stopped_by_the_shells_limits() {
    let loaded = loaded();
    let pack = loaded.new_pack(PACK).expect("the Pack instance is made");
    let error = shell_as(
        &pack,
        Caller::Script,
        &json!({ "command": "while true; do :; done" }),
    )
    .expect_err("the loop passes a limit");
    assert_eq!(error.kind(), ToolErrorKind::Backend);
    assert_eq!(
        error.message(),
        "Shell: the shell did not finish the command: resource limit exceeded: maximum command \
         count exceeded (10000)"
    );
    assert_eq!(run(&pack, "echo after"), answer(0, "after\n"));
}

#[test]
fn output_past_the_cap_keeps_its_start_and_its_end_and_says_so() {
    let loaded = loaded();
    let pack = loaded.new_pack(PACK).expect("the Pack instance is made");
    // 28,893 characters: the numbers 1 to 6000, one to a line.
    let text = run(&pack, "seq 1 6000");
    assert!(
        text.starts_with("Exit code: 0\n\nCommand output:\n\n```\n1\n2\n3\n"),
        "{text}"
    );
    assert!(text.ends_with("5999\n6000\n```"), "{text}");
    assert!(
        text.contains("\n\n[8893 characters of output are left out here]\n\n"),
        "{text}"
    );
}

#[test]
fn a_cut_keeps_half_the_cap_at_each_end_and_counts_characters() {
    let short = "é".repeat(OUTPUT_CAP);
    assert_eq!(middle_cut(&short), short, "at the cap, nothing is cut");

    let long = format!(
        "{}{}{}",
        "a".repeat(OUTPUT_CAP / 2),
        "é".repeat(7),
        "z".repeat(OUTPUT_CAP / 2)
    );
    let cut = middle_cut(&long);
    assert_eq!(
        cut,
        format!(
            "{}\n\n[7 characters of output are left out here]\n\n{}",
            "a".repeat(OUTPUT_CAP / 2),
            "z".repeat(OUTPUT_CAP / 2)
        )
    );
}

#[test]
fn a_stream_the_shell_cut_short_is_reported() {
    let loaded = loaded();
    let pack = loaded.new_pack(PACK).expect("the Pack instance is made");
    // 588,895 bytes twice, over the 1 MiB the shell keeps of one stream.
    let text = run(&pack, "seq 1 100000; seq 1 100000");
    assert!(
        text.ends_with(
            "```\n\nThe command wrote more than the shell keeps of one output stream, so the \
             end of its output is missing."
        ),
        "{}",
        &text[text.len().saturating_sub(300)..]
    );
}

#[test]
fn arguments_that_do_not_match_the_parameters_are_refused() {
    let loaded = loaded();
    let pack = loaded.new_pack(PACK).expect("the Pack instance is made");
    for (args, part) in [
        (json!({}), "missing field `command`"),
        (json!({ "command": 5 }), "invalid type"),
        (
            json!({ "command": "true", "notify_on_output": {} }),
            "unknown field `notify_on_output`",
        ),
        (
            json!({ "command": "true", "block_until_ms": 0 }),
            "block_until_ms is 0, and it must be at least 1",
        ),
        (
            json!({ "command": "true", "block_until_ms": -5 }),
            "invalid value",
        ),
    ] {
        let error = shell_as(&pack, Caller::Script, &args).expect_err("the arguments are refused");
        assert_eq!(error.kind(), ToolErrorKind::InvalidArguments, "{args}");
        assert!(
            error.message().starts_with("Shell: ") && error.message().contains(part),
            "{args}: {}",
            error.message()
        );
    }
}

#[test]
fn model_calls_return_invalid_arguments_and_backend_errors_as_trusted_output() {
    let loaded = loaded();
    let pack = loaded.new_pack(PACK).expect("the Pack instance is made");

    let invalid = shell(&pack, &json!({ "command": "true", "block_until_ms": 0 }))
        .expect("a model call receives invalid-arguments errors as output");
    assert!(invalid.is_trusted());
    assert!(
        invalid.text().starts_with("Shell: ")
            && invalid
                .text()
                .contains("block_until_ms is 0, and it must be at least 1"),
        "{}",
        invalid.text()
    );

    let timed_out = shell(
        &pack,
        &json!({ "command": "sleep 20", "block_until_ms": 50 }),
    )
    .expect("a model call receives timeout errors as output");
    assert!(timed_out.is_trusted());
    assert_eq!(
        timed_out.text(),
        "Shell: the command was stopped at its time limit of 50 ms, before it finished."
    );

    let parse_error = shell(&pack, &json!({ "command": "if true; then" }))
        .expect("a model call receives backend errors as output");
    assert!(parse_error.is_trusted());
    assert_eq!(
        parse_error.text(),
        "Shell: the shell did not finish the command: parse error at line 2, column 1: syntax \
         error: unexpected end of file"
    );
}

#[test]
fn a_description_and_null_for_an_optional_parameter_are_accepted() {
    let loaded = loaded();
    let pack = loaded.new_pack(PACK).expect("the Pack instance is made");
    let output = shell(
        &pack,
        &json!({
            "command": "echo ok",
            "description": "Say ok",
            "working_directory": null,
            "block_until_ms": null,
        }),
    )
    .expect("the command finishes");
    assert_eq!(output.text(), answer(0, "ok\n"));
}

#[test]
fn a_word_is_quoted_so_the_shell_reads_it_as_written() {
    assert_eq!(quoted("/a b"), "'/a b'");
    assert_eq!(quoted("it's"), r"'it'\''s'");
}
