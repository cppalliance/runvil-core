namespace Runvil.Requests

/-- Payload-free Rust Request variants. extract_requests.py checks their names
    and order against the compiled enum used by Scheduler::dispatch. -/
inductive Kind where
  | Infer | Call | Execute | Spawn | Timer | JoinAny | Ready | Status
  | Pending | Concurrency | Note | Receive | Send | Reply | Arrivals | Cancel | CancelTimer
  | ToolCall | ToolCalls | AdhocToolDone | Chat | Store
  deriving DecidableEq

end Runvil.Requests
