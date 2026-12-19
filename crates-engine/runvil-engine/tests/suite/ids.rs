//! Grouping a log by task.

use std::collections::BTreeMap;

use runvil_engine::event::Event;
use runvil_engine::ids::{Provenance, TaskId};

use super::support::{Scenario, TestResult, prompt, text};

const GREET: &str = "
    local first = tasks.spawn('../Reply', { args = 'hello' })
    local second = tasks.spawn('../Reply', { args = 'bye' })
    local results = tasks.join({ first, second })
    return results[1].result .. ' ' .. results[2].result
";

const REPLY: &str = "
    return models.infer(args.text)
";

type Groups = BTreeMap<TaskId, Vec<Provenance>>;

/// Returns the started tasks beside the run's groups.
fn run_greeter() -> TestResult<(Vec<TaskId>, Groups)> {
    let source = prompt("", &[("Greet", GREET), ("Reply", REPLY)]);
    let trace = Scenario::replies([text("hi there"), text("hi there")]).run(&source)?;
    assert_eq!(trace.text()?, "hi there hi there");
    let mut groups = Groups::new();
    let effects = trace.effects.iter().map(|logged| logged.provenance.clone());
    let events = trace.events.iter().map(|event| event.provenance().clone());
    for provenance in effects.chain(events) {
        groups
            .entry(provenance.task.clone())
            .or_default()
            .push(provenance);
    }
    for records in groups.values_mut() {
        records.sort();
    }
    let started = trace
        .events
        .iter()
        .filter_map(|event| match event {
            Event::TaskStarted { task, .. } => Some(task.clone()),
            _ => None,
        })
        .collect();
    Ok((started, groups))
}

#[test]
fn provenance_groups_a_log_by_task_in_start_order_and_the_same_on_every_run() -> TestResult {
    let (started, groups) = run_greeter()?;
    assert_eq!(groups.len(), 3);
    let mut sorted = started.clone();
    sorted.sort();
    assert_eq!(sorted, started);
    assert_eq!(
        started,
        ["0.0".parse::<TaskId>()?, "0.1".parse::<TaskId>()?]
    );
    assert_eq!(run_greeter()?.1, groups);
    Ok(())
}
