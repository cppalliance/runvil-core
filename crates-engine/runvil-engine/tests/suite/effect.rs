//! Answering every kind of effect, and logging each with its answer.

use runvil_engine::Step;
use runvil_engine::effect::{Effect, ToolCallOrigin};
use runvil_types::ToolCaller;
use serde_json::{Value, json};

use super::support::{Scenario, TestResult, prompt, shout, text};

const GREET: &str = "
    local ask = tasks.spawn('../Ask')
    local shout = tasks.spawn('../Shout')
    store.write('note.md', 'hello')
    local results = tasks.join({ ask, shout })
    tasks.join_any({ tasks.spawn('../Quick') }, { timeout = 0.01 })
    return results[1].result .. ' / ' .. results[2].result
";

fn greeter() -> String {
    let ask = "return models.infer('hello')";
    let shout = "return tools.call('example/text/shout', { text = 'hi there' })";
    let sections = [
        ("Greet", GREET),
        ("Ask", ask),
        ("Shout", shout),
        ("Quick", "return 'quick'"),
    ];
    prompt("", &sections)
}

fn scenario() -> Scenario {
    Scenario::tool(shout(), [text("hi there")])
}

#[test]
fn a_partial_answer_leaves_the_other_effect_outstanding_without_reissuing_it() -> TestResult {
    let source = prompt(
        "",
        &[
            (
                "Greet",
                "local child = tasks.spawn('../Ask')
                   store.write('note.md', 'hello')
                   return tasks.join({ child })[1].result",
            ),
            ("Ask", "return models.infer('hello')"),
        ],
    );
    let mut driver = Scenario::default()
        .hold(|effect| matches!(effect, Effect::Chat { .. }))
        .start(&source)?;
    assert_eq!(driver.pump()?, 2);
    assert_eq!(driver.held(), 1);
    assert!(matches!(driver.run.step(), Step::Pending {
        effects, withdrawn, waiting_for_input: false, ..
    } if effects.is_empty() && withdrawn.is_empty()));
    Ok(())
}

#[test]
fn answering_a_batch_in_reverse_gives_the_same_result_as_issue_order() -> TestResult {
    let reversed = scenario().reverse().run(&greeter())?;
    let in_order = scenario().run(&greeter())?;
    let answered_reversed: Vec<_> = reversed
        .effects
        .iter()
        .map(|logged| &logged.provenance)
        .collect();
    let answered_in_order: Vec<_> = in_order
        .effects
        .iter()
        .map(|logged| &logged.provenance)
        .collect();
    assert_ne!(
        answered_reversed, answered_in_order,
        "reversing a batch must change the order its effects are answered in"
    );
    assert_eq!(reversed.text()?, in_order.text()?);
    assert_eq!(reversed.text()?, "hi there / HI THERE");
    Ok(())
}

#[test]
fn a_tool_calls_origin_is_named_at_runvil_effect() -> TestResult {
    let trace = scenario().run(&greeter())?;
    let origin = trace
        .effects
        .iter()
        .find_map(|logged| logged.effect_of("ToolCall"))
        .ok_or("the greeter calls its shout tool before it ends")?;
    let origin: ToolCallOrigin = serde_json::from_value(origin["origin"].clone())?;
    let expected = ToolCallOrigin::new("Shout", ToolCaller::Script).with_entry("0.1.0");
    assert_eq!(origin, expected);
    Ok(())
}

#[test]
fn each_effect_and_its_answer_log_as_one_json_line_that_parses_back() -> TestResult {
    let trace = scenario().run(&greeter())?;
    trace.text()?;

    let log: Vec<String> = trace
        .effects
        .iter()
        .map(|logged| {
            let line = json!({
                "provenance": logged.provenance,
                "effect": logged.effect,
                "answer": logged.answer,
            });
            line.to_string()
        })
        .collect();
    let lines: Vec<Value> = log
        .iter()
        .map(|line| serde_json::from_str(line))
        .collect::<Result<_, _>>()?;
    assert_eq!(lines.len(), trace.effects.len());
    for (line, logged) in lines.iter().zip(&trace.effects) {
        assert_eq!(
            line["effect"], logged.effect,
            "the effect reads back exactly"
        );
        assert_eq!(
            line["answer"], logged.answer,
            "the answer reads back exactly"
        );
    }

    let write = lines
        .iter()
        .find(|line| line["effect"]["Vfs"]["op"].get("Write").is_some())
        .ok_or("the greeter writes its note")?;
    assert_eq!(
        write["effect"],
        json!({ "Vfs": {
            "store": "0",
            "op": { "Write": { "path": "note.md", "contents": "hello" } },
        } }),
        "the record names the store the run starts with by the root chain's id"
    );
    assert_eq!(write["answer"], json!({ "Vfs": { "Ok": "Unit" } }));
    Ok(())
}
