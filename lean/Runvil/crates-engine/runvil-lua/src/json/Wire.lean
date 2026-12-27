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

end Runvil.JsonWire
