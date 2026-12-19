//! Jumps and observation boundaries.

use super::*;
use crate::execute::tests::context::sequence;

#[test]
fn jump_transfer_skips_the_jumpers_remaining_blocks() {
    let md = sections(&[
        (
            "Check",
            "store.write('seen.txt', 'check')\n\
             jump('../Help')\n\
             store.write('seen.txt', 'should-not-run')",
        ),
        ("Accept", "return 'accepted'"),
        ("Help", "return 'helped:' .. store.read('seen.txt')"),
    ]);
    let trace = scheduler_scenario(md).run();

    assert_eq!(trace.text(), "helped:check");
    assert_eq!(trace.read("seen.txt").expect("seen"), "check");
}

#[test]
fn section_cannot_jump_to_itself() {
    let md = sections(&[("Self", "jump('../Self')")]);
    let rendered = scheduler_scenario(md).run().error().to_string();
    assert!(rendered.contains("not found"), "{rendered}");
}

#[test]
fn jump_to_off_walk_section_runs_it() {
    let md = sections(&[
        ("A", "jump('../B')"),
        ("B", "return 'b-ran'"),
        ("C", "return 'c-ran'"),
    ]);
    assert_eq!(scheduler_scenario(md).run().text(), "b-ran");
}

#[test]
fn var_persists_across_a_jump() {
    let md = sections(&[
        ("A", "var.from_a = 'a'\njump('../C')"),
        ("B", "error('the jump must skip B')"),
        (
            "C",
            "assert(var.from_a == 'a', 'the jump keeps the jumper writes')\n\
             var.from_c = 'c'",
        ),
        (
            "D",
            "assert(var.from_c == 'c', 'fall-through after the jumped target keeps var')\n\
             return var.from_a .. var.from_c",
        ),
    ]);
    assert_eq!(scheduler_scenario(md).run().text(), "ac");
}

#[test]
fn a_jump_fires_section_finished_for_the_jumper_before_the_target_starts() {
    let md = sections(&[("A", "jump('../B')"), ("B", "return 'b-ran'")]);
    let trace = scheduler_scenario(md).run();

    assert_eq!(trace.text(), "b-ran");
    let started = detail::SECTION_STARTED.to_string();
    let finished = detail::SECTION_FINISHED.to_string();
    let boundaries: Vec<(String, String)> = sequence(&trace)
        .into_iter()
        .filter(|(_, event)| event == &started || event == &finished)
        .collect();
    assert_eq!(
        boundaries,
        vec![
            ("A".to_owned(), started.clone()),
            ("A".to_owned(), finished.clone()),
            ("B".to_owned(), started),
            ("B".to_owned(), finished),
        ]
    );
}

#[test]
fn an_erroring_section_reports_started_but_not_finished() {
    let md = sections(&[("Only", "error('expected failure')")]);
    let trace = scheduler_scenario(md).run();

    assert!(!trace.error().is_canceled());
    let observed = sequence(&trace);
    assert!(observed.contains(&("Only".to_string(), detail::SECTION_STARTED.to_string())));
    assert!(
        !observed
            .iter()
            .any(|(_, event)| event == &detail::SECTION_FINISHED.to_string())
    );
}

#[test]
fn a_failed_jump_resolution_finishes_the_jumper_and_fails_on_the_jump_line() {
    let md = sections(&[("A", "var.before = true\njump('../Missing')")]);
    let trace = scheduler_scenario(md).run();

    let error = trace.error();
    assert!(error.to_string().contains("not found"), "{error}");
    assert_eq!(error.at, at_line(11), "{error:?}");
    let observed = sequence(&trace);
    assert!(observed.contains(&("A".to_string(), detail::SECTION_FINISHED.to_string())));
}
