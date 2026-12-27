import Std.Data.HashMap.Lemmas

/-! Interface supplied to the extracted effect-table methods. Payloads are
    opaque. The operations below model successful allocation and Rust's
    checked arithmetic. A map retains a key with value none after withdrawal. -/
namespace Runvil.Extracted

structure Issued (P E : Type) where
  id : UInt64
  provenance : P
  effect : E

structure Round (Origin : Type) where
  id : UInt64
  origin : Origin

structure Access (A : Type) where
  value : A
  id : UInt64

structure Tool (A : Type) where
  metadata : A
  access : Access A
  changes_files : Bool

inductive Continuation (A : Type) where
  | Infer (round : UInt64) (debug : Option A)
  | Chat (round : UInt64) (debug : Option A)
  | Render (binding : A)
  | ToolCall (held : Tool A)
  | Vfs (op : A)
  | ToolVfs
  | Timer (task : A)

structure Waiting (A : Type) where
  chain : UInt32
  resume : Continuation A

inductive Asking (A : Type) where
  | Awaited (chain : UInt32) (access : Access A) (changes_files : Bool)
  | Orphaned
  | NotACall

inductive Arrival (Pending : Type) where
  | Awaited (pending : Pending)
  | Orphaned
  | Unknown

structure EffectTable (Map IssuedEffect : Type) where
  outstanding : Map
  issued : Array IssuedEffect
  withdrawn : Array UInt64
  next_effect : UInt64
  next_round : UInt64

abbrev Remove (Map Pending Error : Type) :=
  Map → UInt64 → Except Error (Option (Option Pending) × Map)

abbrev Entries (A : Type) := Std.HashMap UInt64 (Option (Waiting A))
abbrev M := Except Unit

namespace Lib

def increment (n : UInt64) : M UInt64 :=
  if n.toNat + 1 < 2^64 then .ok (n + 1) else .error ()

def push (xs : Array α) (x : α) : M (Array α) := .ok (xs.push x)
def take (xs : Array α) : M (Array α × Array α) := .ok (xs, #[])
def slice (xs : Array α) : M (Array α × (Array α → Array α)) := .ok (xs, id)
def sort (xs : Array UInt64) : M (Array UInt64) := .ok xs.toList.mergeSort.toArray

def insert (m : Entries α) (i : UInt64) (v : Option (Waiting α)) :=
  Except.ok (ε := Unit) (m[i]?, m.insert i v)

def get (m : Entries α) (i : UInt64) : M (Option (Option (Waiting α))) := .ok m[i]?
def isEmpty (m : Entries α) : M Bool := .ok m.isEmpty

/-- The backward function writes the value back through the mutable borrow.
    A missing key provides no mutable reference. -/
def getMut (m : Entries α) (i : UInt64) :
    M (Option (Option (Waiting α)) × (Option (Option (Waiting α)) → Entries α)) :=
  .ok (m[i]?, fun v => match v with
    | none => m
    | some w => m.insert i w)

inductive Flow (α : Type) where
  | Continue (value : α)
  | Break (residual : Unit)

def branch (o : Option α) : M (Flow α) :=
  .ok (match o with | some x => .Continue x | none => .Break ())

def branchMut (o : Option α) : M (Flow α × (Flow α → Option α)) := do
  return (← branch o, fun f => match f with | .Continue x => some x | .Break _ => none)

def fromResidual (β : Type) (_ : Unit) : M (Option β) := .ok none
def containsKey (m : Entries α) (i : UInt64) : Id Bool := m.contains i
def accessId (a : Access α) : M UInt64 := .ok a.id
def optionTake (o : Option α) : M (Option α × Option α) := .ok (o, none)

/-- The retained predicate borrows the same map on every call. -/
def retain (pred : Entries α → UInt64 → Bool × Entries α)
    (xs : Array UInt64) (m : Entries α) : M (Array UInt64) :=
  .ok (xs.filter fun i => (pred m i).1)

end Lib
end Runvil.Extracted
