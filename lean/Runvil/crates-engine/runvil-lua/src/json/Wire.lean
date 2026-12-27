import Runvil.«crates-engine».«runvil-lua».src.json.Scalar
import Runvil.«crates-engine».«runvil-lua».src.json.EncodeLines

/-! Model the compact serializer's string width, checked against the
    Engine in tests/json/encode.rs. This is a wire-size model, not a
    proof of Serde or the capacity of its output buffer. -/
namespace Runvil.JsonWire
open JsonScalar
open JsonObject (Name)

def width (b : UInt8) : Nat :=
  if b = 34 ∨ b = 92 ∨ b = 8 ∨ b = 9 ∨ b = 10 ∨ b = 12 ∨ b = 13 then 2
  else if b < 32 then 6 else 1

def content (s : String) : Nat := (s.toUTF8.data.toList.map width).sum

private theorem append (s t : String) : content (s ++ t) = content s + content t := by
  simp [content, ByteArray.data_append]

private theorem bound (s : String) : content s ≤ 6 * s.utf8ByteSize := by
  have all (xs : List UInt8) : (xs.map width).sum ≤ 6 * xs.length := by
    induction xs with
    | nil => simp
    | cons x xs ih =>
      have n : width x ≤ 6 := by unfold width; split <;> first | decide | split <;> decide
      rw [List.map_cons, List.sum_cons, List.length_cons]
      omega
  exact all s.toUTF8.data.toList

/-- Invalid UTF-8 and escape expansion do not multiply. A replacement
    is three literal bytes, less than the six needed by a NUL byte. -/
theorem lossy_width {n : Nat} {s : String} (decoded : Lossy n s) :
    content s ≤ 6 * n := by
  induction decoded with
  | empty => decide
  | valid s _ ih =>
    rw [append]
    have part := bound s
    omega
  | invalid =>
    have cost : content "�" = 3 := by decide
    rw [append, cost]
    omega

theorem quoted (debug store : Bool) (b out : Walk.WalkBudget) (k : Name) (s : String)
    (decoder : k.valid = false → Lossy k.bytes k.text)
    (call : convert debug store b (.text k) = (.ok (.text s), out)) :
    content s + 2 ≤ 6 * (b.bytes - out.bytes) + 2 := by
  obtain ⟨debit, bytes, _⟩ := retained debug store b out k s decoder call
  have node : 1 ≤ b.nodes := by omega
  rw [text_budget _ _ _ _ node] at call
  dsimp only at call
  split at call <;> try cases call
  split at call <;> cases call
  by_cases valid : k.valid = true
  · have same : k.text.utf8ByteSize = k.bytes := by
      cases k <;> simp [Name.valid, Name.text, Name.bytes] at *
    have cap := bound k.text
    omega
  · have cap := lossy_width (decoder (Bool.eq_false_iff.mpr valid))
    omega

open EncodeLines

/-- A string row whose caller has supplied the charged byte count. -/
structure Row where
  charged : Nat
  text : String

private theorem rows_size (write : Row → Except ε Bytes)
    (conforms : ∀ r data, write r = .ok data → data.length = content r.text + 2)
    (rs : List Row) (budget : ∀ r ∈ rs, content r.text ≤ 6 * r.charged)
    (data : Bytes) (done : lines write rs = .ok data) :
    data.length ≤ 6 * (rs.map Row.charged).sum + 3 * rs.length := by
  induction rs generalizing data with
  | nil => cases done; simp
  | cons r rs ih =>
    rw [lines] at done
    cases first : write r with
    | error => rw [first] at done; contradiction
    | ok prefixBytes =>
      rw [first] at done
      cases next : lines write rs with
      | error => rw [next] at done; contradiction
      | ok tail =>
        rw [next] at done
        cases done
        have head := conforms r prefixBytes first
        have b := budget r (by simp)
        have t := ih (fun x mem => budget x (by simp [mem])) tail next
        simp only [List.length_append, List.length_cons, List.length_nil,
          List.map_cons, List.sum_cons]
        omega

/-- Charge both quotes and one LF per row on the extracted streaming
    path. The writer correspondence is an explicit trust boundary. -/
theorem lines_size (write : Row → Except ε Bytes)
    (conforms : ∀ r data, write r = .ok data → data.length = content r.text + 2)
    (input : List (Except δ Row)) (rs : List Row) (ready : collect input = .ok rs)
    (budget : ∀ r ∈ rs, content r.text + 2 ≤ 6 * r.charged + 2)
    (data : Bytes) (done : (stream write (.ok []) input).1 = .ok (.ok data)) :
    data.length ≤ 6 * (rs.map Row.charged).sum + 3 * rs.length := by
  rw [ordered_result, ready] at done
  exact rows_size write conforms rs (fun r mem => by have h := budget r mem; omega)
    data (Except.ok.inj done)

open Walk

/-! Successful strict encodings only. The first charge list keeps
    object-key preflight separate from the later value visits. The two
    lists concatenate at each object boundary. A compact numeric token
    of at most 24 bytes is a premise, as are ordinary punctuation and
    the correspondence between each visit and its charge. -/
inductive Part where
  | value | items | fields | rows

def comma (rest : Nat) := if rest = 0 then 0 else 1

inductive Layout : Part → List Charge → List Charge → Nat → Prop
  | atom {n} (positive : 0 < n) (short : n ≤ 24) : Layout .value [] [.node] n
  | text (s : String) :
      Layout .value [] [.node, .text s.toUTF8.data.toList] (content s + 2)
  | array {charges n} : Layout .items [] charges n →
      Layout .value [] (.node :: charges) (n + 2)
  | object {keys charges n} : Layout .fields keys charges n →
      Layout .value [] (.node :: (keys ++ charges)) (n + 2)
  | emptyItems : Layout .items [] [] 0
  | emptyFields : Layout .fields [] [] 0
  | emptyRows : Layout .rows [] [] 0
  | item {cs rest n m} : Layout .value [] cs n → Layout .items [] rest m →
      Layout .items [] (cs ++ rest) (n + comma m + m)
  | field {cs keys rest n m} (key : String) : Layout .value [] cs n →
      Layout .fields keys rest m →
      Layout .fields (.text key.toUTF8.data.toList :: keys) (cs ++ rest)
        (content key + 3 + n + comma m + m)
  | row {cs rest n m} : Layout .value [] cs n → Layout .rows [] rest m →
      Layout .rows [] (cs ++ rest) (n + 1 + m)

private def allowance (cs : List Charge) :=
  6 * (cs.map Charge.bytes).sum + 28 * (cs.map Charge.nodes).sum

private theorem split_cost (a b : List Charge) :
    allowance (a ++ b) = allowance a + allowance b := by
  simp only [allowance, List.map_append, List.sum_append]
  omega

private theorem node_cost (cs : List Charge) :
    allowance (.node :: cs) = 28 + allowance cs := by
  simp only [allowance, List.map_cons, Charge.bytes, Charge.nodes, List.sum_cons]
  omega

private theorem text_cost (s : String) (cs : List Charge) :
    allowance (.text s.toUTF8.data.toList :: cs) = 6 * s.utf8ByteSize + allowance cs := by
  have len : s.toUTF8.data.toList.length = s.utf8ByteSize := rfl
  simp only [allowance, List.map_cons, Charge.bytes, Charge.nodes, List.sum_cons, len]
  omega

private def reserve : Part → Nat
  | .value => 4
  | _ => 0

private theorem layout_bound {part keys cs n} (h : Layout part keys cs n) :
    n + reserve part ≤ allowance keys + allowance cs := by
  have zero : allowance [] = 0 := rfl
  induction h with
  | text s =>
    have cap := bound s
    rw [node_cost, text_cost, zero, reserve]
    omega
  | field key _ _ ih tail =>
    have cap := bound key
    simp only [text_cost, split_cost, reserve]
    simp only [reserve, zero] at ih tail
    unfold comma
    split <;> omega
  | item x y ih tail =>
    simp only [split_cost, reserve]
    simp only [reserve, zero] at ih tail
    unfold comma
    split <;> omega
  | _ =>
    simp only [reserve, node_cost, split_cost, zero] at *
    omega

/-- An accepted strict encoding or row stream fits six bytes per
    charged byte and 28 per visited value, including all punctuation.
    Hence twice the payload is at most nineteen times the heap ceiling.
    This is a loose bound on output length, not peak allocated space. -/
theorem payload {part cs n} (layout : Layout part [] cs n)
    (limit : Option Nat) (paid : (walk (WalkBudget.for_vm limit) cs).isSome = true) :
    n ≤ 6 * (cs.map Charge.bytes).sum + 28 * (cs.map Charge.nodes).sum ∧
    2 * n ≤ 19 * limit.getD (64 * 1024 * 1024) := by
  have size := layout_bound layout
  have fits := (vm_acceptance limit cs).mp paid
  have zero : allowance [] = 0 := rfl
  rw [zero, allowance] at size
  omega

end Runvil.JsonWire
