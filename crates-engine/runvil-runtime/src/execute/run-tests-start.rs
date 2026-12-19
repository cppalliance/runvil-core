//! The run's first step: a run whose only section returns a literal is
//! done at once, a run that cannot start reports its failure with no run
//! events, and so does a run an answer decides before it starts.

use super::*;

#[test]
fn a_run_whose_only_section_returns_a_literal_is_done_at_its_first_step() {
    let mut run = rig_of("return 'hello'");
    assert_eq!(
        run.finished().expect("the literal run is done at once"),
        "hello"
    );
}

#[test]
fn a_run_that_cannot_start_reports_its_failure_on_the_first_step() {
    let source = one_section("return 'done'").replacen("runvil: 0", "runvil: 7", 1);
    let mut run = Scenario::new(source).into_rig();
    let (result, events) = run.finish();
    assert!(events.is_empty(), "nothing ran, nothing reported");
    let error = result.expect_err("an unsupported version fails the run");
    assert_eq!(
        (error.code, error.located_message()),
        (
            ErrorCode::UnsupportedVersion,
            "unsupported runvil version: 7 (this build supports major 0) (at prompt:4)".to_owned()
        )
    );
    assert!(
        run.decided_for_test(),
        "a run that never started is decided"
    );
    let again = run.finished().expect_err("a finished run stays done");
    assert_eq!(again.code, ErrorCode::Internal, "{again:?}");
}

#[test]
fn a_run_whose_arguments_are_refused_reports_its_failure_on_the_first_step() {
    let mut run = Scenario::one("return 'never runs'").args("").into_rig();
    let (result, events) = run.finish();
    assert!(events.is_empty(), "nothing ran, nothing reported");
    let error = result.expect_err("text that is no JSON object fails the run");
    assert_eq!(
        (error.code, error.located_message()),
        (
            ErrorCode::ArgsInvalid,
            "the arguments are not valid JSON: EOF while parsing a value at line 1 column 0"
                .to_owned()
        )
    );
    assert!(
        run.decided_for_test(),
        "a run that never started is decided"
    );
}

#[test]
fn an_answer_before_the_first_step_fails_the_run_with_no_run_events() {
    let mut run = rig_of("return 'never runs'");
    run.resume(EffectId(7), EffectAnswer::Timer);
    assert!(run.decided_for_test(), "the stray answer decides the run");
    let (result, events) = run.finish();
    assert!(
        events.is_empty(),
        "a run that never started reports no run events: {events:?}"
    );
    let error = result.expect_err("a stray answer fails the run");
    assert_eq!(error.code, ErrorCode::Internal, "{error:?}");
    let message = error.located_message();
    assert!(
        message.contains("an answer arrived for an effect the run did not issue"),
        "{message}"
    );
}
