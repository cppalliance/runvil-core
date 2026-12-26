import Runvil.«crates-engine».«runvil-engine-types».src.emitter.Thinking

/-! Ownership of successful model-turn reports in scheduler/chat.rs.

    The adapter for Thinking checks the reviewed report_model_turn and
    assistant_reply bodies. Aeneas does not support the lifecycle function
    pointers. This projection composes the extracted owned thinking path
    with the response and reply string fields. Inputs are the completion
    accessors' results. Grant choices are arbitrary, covering partial
    reporting and intervening exhaustion. Each granted builder runs once.

    We count explicit copies needed for the three selected events after
    assembling the optional reasoning and visible text. This excludes
    aggregation itself, request/response JSON, metrics, lifecycle and
    diagnostic events, failure reporting, key allocation and buffer growth.
    It does not address allocator behavior or total peak memory. -/
namespace Runvil.ModelTurn

open Runvil.Emitter (Provenance)
open Runvil.Emitter.Thinking

structure Turn where
  scope : String
  turn : UInt32
  round : UInt64
  model : String
  debug : Bool
  reasoning : Option String
  finish : String
  visible : String
  metrics : Bool
  pendingCalls : Bool
  diagnostics : List String
  stoppedAtLength : Bool

structure Grants where
  response : Bool
  thought : Option Provenance
  reply : Bool

structure Result where
  response : Option (String × Option String)
  reply : Option (String × String × String)
  returned : String

def hasReply (t : Turn) := !t.visible.isEmpty || t.metrics || !t.pendingCalls

inductive Channel where
  | request | response | completed | degraded (message : String)
  | thinking | truncated | reply

/-- Attempted channel order. This is also the ordinary event order when
    all stamps are granted and no concurrent producer interleaves events.
    The length test is on the enum, not its normalized display string. -/
def attempts (t : Turn) : List Channel := Id.run do
  let mut reports := []
  if t.debug then reports := [.request, .response]
  reports := reports ++ [.completed]
  for message in t.diagnostics do
    reports := reports ++ [.degraded message]
  if let some _ := t.reasoning.filter (fun s => !s.isEmpty) then
    reports := reports ++ [.thinking]
  if hasReply t then
    if t.stoppedAtLength then reports := reports ++ [.truncated]
    reports := reports ++ [.reply]
  return reports

private def debugFields (t : Turn) (issued : Bool) : Trace (Option (String × Option String)) := do
  if t.debug && issued then
    let _ ← copyString t.scope
    let finish ← copyString t.finish
    let thought ← t.reasoning.mapM copyString
    pure (some (finish, thought))
  else pure none

private def replyFields (t : Turn) (issued : Bool) : Trace (Option (String × String × String)) := do
  if hasReply t && issued then
    let _ ← copyString t.scope
    let text ← copyString t.visible
    let finish ← copyString t.finish
    let model ← copyString t.model
    pure (some (text, finish, model))
  else pure none

def report (t : Turn) (g : Grants) : Trace Result := do
  let debug ← debugFields t g.response
  if let some thought := t.reasoning.filter (fun s => !s.isEmpty) then
    thinking g.thought t.scope t.turn t.round t.model thought
  let reply ← replyFields t g.reply
  pure ⟨debug, reply, t.visible⟩

def expected (t : Turn) (g : Grants) : Result :=
  ⟨if t.debug && g.response then some (t.finish, t.reasoning) else none,
   if hasReply t && g.reply then some (t.visible, t.finish, t.model) else none,
   t.visible⟩

def thoughtEvent (t : Turn) (g : Grants) : Option Event := do
  let text ← t.reasoning.filter (fun s => !s.isEmpty)
  let key ← g.thought
  pure (.Thinking t.scope key t.turn t.round t.model text)

/-- One destination per copied field. Response needs an independent
    reasoning string when present, including a signed empty string.
    Thinking consumes the aggregate. Only Response and AssistantReply
    own copies of the finish label. The return value keeps the visible
    text, so AssistantReply also requires its own copy. -/
def costs (scope : String) (fields : Result) (thought : Option Event) : List Nat :=
  let responseCopies := match fields.response with
    | none => []
    | some (finish, reasoning) =>
      [scope.utf8ByteSize, finish.utf8ByteSize] ++ reasoning.toList.map String.utf8ByteSize
  let thinkingCopies := match thought with
    | none => []
    | some (.Thinking s _ _ _ model _) => [s.utf8ByteSize, model.utf8ByteSize]
  let replyCopies := match fields.reply with
    | none => []
    | some (text, finish, model) =>
      [scope.utf8ByteSize, text.utf8ByteSize, finish.utf8ByteSize, model.utf8ByteSize]
  responseCopies ++ thinkingCopies ++ replyCopies

theorem report_exact (t : Turn) (g : Grants) (prior : List Nat) :
    report t g ⟨none, prior⟩ =
      (expected t g, ⟨thoughtEvent t g, prior ++ costs t.scope (expected t g) (thoughtEvent t g)⟩) := by
  cases response : t.debug && g.response <;>
    cases reply : hasReply t && g.reply <;>
    cases reason : t.reasoning <;>
    simp [report, expected, thoughtEvent, debugFields, replyFields, costs, response, reply, reason,
      copyString, bind, StateT.bind, pure, StateT.pure, Option.mapM, Functor.map, StateT.map]
  all_goals
    generalize Option.filter _ _ = selected
    cases selected <;> cases g.thought <;>
      simp [issued, refused, bind, StateT.bind, pure, StateT.pure, copyString]

private theorem diagnostics_order (messages : List String) :
    (messages.map (fun m => [Channel.degraded m])).flatten = messages.map Channel.degraded := by
  induction messages <;> simp_all

theorem order (t : Turn) :
    attempts t =
      (if t.debug then [.request, .response] else []) ++ [.completed] ++
      t.diagnostics.map Channel.degraded ++
      (if (t.reasoning.filter fun s => !s.isEmpty).isSome then [.thinking] else []) ++
      (if hasReply t then (if t.stoppedAtLength then [.truncated, .reply] else [.reply])
       else []) := by
  unfold attempts
  generalize Option.filter _ _ = selected
  cases selected <;> cases t.debug <;> cases hasReply t <;> cases t.stoppedAtLength <;>
    simp [diagnostics_order]

/-- A successful non-debug turn with visible text and reasoning needs
    one finish label for AssistantReply and zero copies of reasoning. -/
theorem ordinary_success (t : Turn) (key : Provenance) (thought : String)
    (normal : t.debug = false) (present : t.reasoning = some thought)
    (nonempty : thought.isEmpty = false) (text : t.visible.isEmpty = false) :
    report t ⟨false, some key, true⟩ ⟨none, []⟩ =
      (⟨none, some (t.visible, t.finish, t.model), t.visible⟩,
       ⟨some (.Thinking t.scope key t.turn t.round t.model thought),
         [t.scope.utf8ByteSize, t.model.utf8ByteSize, t.scope.utf8ByteSize,
          t.visible.utf8ByteSize, t.finish.utf8ByteSize, t.model.utf8ByteSize]⟩) := by
  rw [report_exact]
  simp [expected, thoughtEvent, costs, hasReply, normal, present, Option.filter, nonempty, text]

/-- In debug mode a response owns a second copy of reasoning while the
    original goes to Thinking. Each of the two finish fields owns a copy. -/
theorem debug_success (t : Turn) (key : Provenance) (thought : String)
    (debug : t.debug = true) (present : t.reasoning = some thought)
    (nonempty : thought.isEmpty = false) (showReply : hasReply t = true) :
    report t ⟨true, some key, true⟩ ⟨none, []⟩ =
      (⟨some (t.finish, some thought), some (t.visible, t.finish, t.model), t.visible⟩,
       ⟨some (.Thinking t.scope key t.turn t.round t.model thought),
         [t.scope.utf8ByteSize, t.finish.utf8ByteSize, thought.utf8ByteSize,
          t.scope.utf8ByteSize, t.model.utf8ByteSize, t.scope.utf8ByteSize,
          t.visible.utf8ByteSize, t.finish.utf8ByteSize, t.model.utf8ByteSize]⟩) := by
  rw [report_exact]
  simp [expected, thoughtEvent, costs, debug, present, Option.filter, nonempty, showReply]

/-- The raw exchange can include empty signed reasoning. The debug field
    preserves it, but there is no empty Thinking event. -/
theorem signed_empty (t : Turn) (key : Provenance) (debug : t.debug = true)
    (signed : t.reasoning = some "") :
    let result := report t ⟨true, some key, true⟩ ⟨none, []⟩
    result.1.response = some (t.finish, some "") ∧ result.2.event = none := by
  simp [report_exact, expected, thoughtEvent, debug, signed, Option.filter]

theorem tool_only (t : Turn) (empty : t.visible.isEmpty = true)
    (tools : t.pendingCalls = true) (metrics : t.metrics = false) (g : Grants) :
    (report t g ⟨none, []⟩).1.reply = none := by
  simp [report_exact, expected, hasReply, empty, tools, metrics]

/-- Even when the debug request consumed the last stamp, the caller
    receives the visible reply without copying either metadata field. -/
theorem refused_all (t : Turn) :
    report t ⟨false, none, false⟩ ⟨none, []⟩ = (⟨none, none, t.visible⟩, ⟨none, []⟩) := by
  rw [report_exact]
  simp [expected, thoughtEvent, costs]

end Runvil.ModelTurn
