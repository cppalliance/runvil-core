//! One tool round with a temporary workspace instruction and an acknowledged
//! checkpoint. Run with `cargo run -p runvil-context --example standalone`.

use runvil_context::{Conversation, InferenceResponse, Record, TokenBudget};
use runvil_types::{Error, ToolCall, ToolReply};

fn main() -> Result<(), Error> {
    let mut committed = Conversation::default();
    committed.push(Record::user("We are preparing a release."))?;
    let next = turn(&committed)?;
    let snapshot = next.project()?;
    assert_eq!(
        snapshot.last().map(runvil_context::SharedItem::content),
        Some("Ship 0.3.")
    );
    assert!(
        snapshot
            .iter()
            .all(|item| item.content() != "Workspace: demo")
    );
    Ok(())
}

fn turn(committed: &Conversation) -> Result<Conversation, Error> {
    let mut working = committed.clone();
    working.push(Record::user("Workspace: demo"))?;
    let persistent = working.records().len();
    working.push(Record::user("Which version?"))?;
    let sent = working.project()?;
    let response = InferenceResponse::tool_calls(
        "local",
        vec![ToolCall::from_parts(
            "version",
            "read",
            serde_json::json!({"path":"VERSION"}),
        )?],
    )?;
    let budget = TokenBudget::from_input_limit(Some(4096));
    let limit = budget.tool_reply_bytes(&sent, &response);
    let replies = response
        .iter_pending_calls()
        .map(|call| {
            assert!(limit >= 3);
            ToolReply::text(call, "0.3")
        })
        .collect();
    working.append_exchange(&response, replies)?;
    working.push(Record::user("Give only the release decision."))?;
    let follow_up = working.project()?;
    assert_eq!(follow_up[1].content(), "Workspace: demo");
    assert!(std::ptr::eq(&raw const *sent[0], &raw const *follow_up[0]));
    working.append_exchange(&InferenceResponse::text("local", "Ship 0.3.")?, vec![])?;

    // Commit shared record handles, excluding instructions scoped to this turn.
    let mut checkpoint = committed.clone();
    for record in &working.records()[persistent..] {
        checkpoint.push(record.clone())?;
    }
    checkpoint.project()?;
    Ok(checkpoint)
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_acknowledged_history_survives() -> Result<(), runvil_types::Error> {
        let original = super::Conversation::default();
        let mut initial = original.clone();
        initial.push(super::Record::user("Earlier context"))?;
        let candidate = super::turn(&initial)?;
        assert_eq!(initial.records().len(), 1);
        assert!(candidate.records().len() > initial.records().len());
        super::main()
    }
}
