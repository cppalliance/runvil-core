import Runvil

/-! Replay the same observations as effect_table_matches_the_shared_lean_trace.
    The expected output fields are never used to update the model. -/
open Runvil

private def ids (items : List Nat) : String :=
  if items.isEmpty then "-" else String.intercalate "," (items.map toString)

private def classify : Arrival → String
  | .awaited => "awaited"
  | .orphaned => "orphaned"
  | .unknown => "unknown"

private def replay (s : Table) (line : String) : Except String Table := do
  let parseId (raw : String) : Except String Nat :=
    match raw.toNat? with
    | some i => .ok i
    | none => .error "expected a numeric effect id"
  let (action, expected) ← match line.splitOn " " with
    | ["issue", _] => pure (Action.issue, s!"issue {s.nextId}")
    | ["orphan", raw] => pure (Action.orphan (← parseId raw), line)
    | ["orphan_all"] => pure (Action.orphanAll, line)
    | ["arrive", raw, _] =>
      let i ← parseId raw
      pure (Action.arrive i, s!"arrive {i} {classify (s.arrival i)}")
    | ["step", _, _, _] =>
      pure (Action.step, s!"step {ids s.issued} {ids s.withdrawals} {s.outstanding.isEmpty}")
    | _ => throw "invalid action"
  unless line == expected do
    throw s!"model produced '{expected}'"
  return s.advance action

def main : IO Unit := do
  let lines ← IO.FS.lines "Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/traces.txt"
  if lines.isEmpty then throw (IO.userError "empty effect trace")
  let mut s : Table := {}
  for line in lines, n in [1:lines.size + 1] do
    match replay s line with
    | .ok next => s := next
    | .error msg => throw (IO.userError s!"traces.txt line {n} ({line}) {msg}")
  IO.println s!"{lines.size} effect trace entries passed"
