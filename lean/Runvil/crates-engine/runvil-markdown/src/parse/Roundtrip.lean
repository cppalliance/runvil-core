import Runvil.«crates-engine».«runvil-markdown».src.parse.Events
import Runvil.«crates-engine».«runvil-markdown».src.Render

/-!
Normalized nonblank bodies through the writer. The marks supply their
actual ranges. For this theorem each construct spans at least one byte
and ends at a line boundary or before only blank bytes on its line.
No ordering or disjointness of the starts is needed.
-/
namespace Runvil.Markdown.Roundtrip
open Assembly Sources Block Events Render

variable (fields : Fields) (body : Bytes)

private theorem skipped (xs : Bytes) :
    let rest := xs.drop (xs.takeWhile (· != 10)).length
    rest = [] ∨ rest.head? = some 10 := by
  induction xs with
  | nil => exact .inl rfl
  | cons b bs ih =>
    by_cases lf : b = 10
    · subst b; exact .inr rfl
    · have keep : (b != 10) = true := by simpa
      simp only [List.takeWhile, keep, List.length_cons, List.drop_succ_cons]
      exact ih

private theorem line_end (xs : Bytes) : terminated (xs.take (lineStart xs)) := by
  have bound : (xs.reverse.takeWhile (· != 10)).length ≤ xs.length := by
    simpa using (List.takeWhile_prefix (l := xs.reverse) (· != 10)).length_le
  have same : (xs.take (lineStart xs)).reverse =
      xs.reverse.drop (xs.reverse.takeWhile (· != 10)).length := by
    rw [List.reverse_take, lineStart, Nat.sub_sub_self bound]
  rcases skipped xs.reverse with empty | endLF
  · exact .inl (by simpa using same.trans empty)
  · exact .inr (by rw [← List.head?_reverse, same, endLF])

private theorem prefix_end {xs ys : Bytes} (before : xs <+: ys) :
    terminated (ys.take (lineStart xs)) := by
  obtain ⟨tail, rfl⟩ := before
  rw [List.take_append_of_le_length (show lineStart xs ≤ xs.length from Nat.sub_le ..)]
  exact line_end _


/-- The marker may end before whitespace at the end of the line, or
    right at EOF. In either case a later prose block starts after LF. -/
def Boundary (cursor : Nat) : Prop :=
  terminated (body.take cursor) ∨
    ((body.drop cursor).takeWhile (· != 10)).all Events.blank = true

private theorem lf_before_text {xs ys : Bytes} (part : xs <+: ys)
    (line : (ys.takeWhile (· != 10)).all Events.blank = true)
    (text : xs.any (fun b => !Events.blank b) = true) : 10 ∈ xs.takeWhile Events.blank := by
  induction xs generalizing ys with
  | nil => simp at text
  | cons x xs ih =>
    obtain ⟨extra, rfl⟩ := part
    by_cases lf : x = 10
    · subst x
      simp [List.takeWhile, Events.blank]
    · have keep : (x != 10) = true := by simpa
      simp only [List.cons_append, List.takeWhile, keep, List.all_cons, Bool.and_eq_true] at line
      have rest := ih (ys := xs ++ extra) ⟨_, rfl⟩ line.2 (by simpa [line.1] using text)
      simp [List.takeWhile, line.1, rest]

private theorem positive {xs : Bytes} (lf : 10 ∈ xs) : 0 < lineStart xs := by
  suffices short : ∀ bs : Bytes, 10 ∈ bs → (bs.takeWhile (· != 10)).length < bs.length by
    have bound := short xs.reverse (by simpa)
    rw [List.length_reverse] at bound
    exact Nat.sub_pos_of_lt bound
  intro bs
  induction bs with
  | nil => simp
  | cons b bs ih =>
    intro mem
    by_cases h : b = 10
    · subst b; simp [List.takeWhile]
    · have keep : (b != 10) = true := by simpa
      simp only [List.takeWhile, keep, List.length_cons]
      exact Nat.succ_lt_succ (ih ((List.mem_cons.mp mem).resolve_left (Ne.symm h)))

private theorem prose_lines (lo hi : Nat) (prior : Boundary body lo)
    {p : Nat × Data} (appears : p ∈ Events.prose fields body lo hi) :
    terminated (body.take p.1) := by
  simp only [Events.prose] at appears
  split at appears
  · rename_i chosen
    rw [List.mem_singleton] at appears
    subst p
    let gap := (body.take hi).drop lo
    have inside : gap <+: body.drop lo := by
      unfold gap
      rw [List.drop_take]
      exact List.take_prefix ..
    have last := prefix_end ((List.takeWhile_prefix Events.blank).trans inside)
    change terminated (body.take (lo + lineStart (gap.takeWhile Events.blank)))
    rw [List.take_add]
    rcases last with empty | ends
    · rw [empty, List.append_nil]
      rcases prior with done | rest
      · exact done
      · have lf := lf_before_text inside rest chosen.2
        have after := positive lf
        have bound : lineStart (gap.takeWhile Events.blank) ≤ (body.drop lo).length :=
          Nat.le_trans (Nat.sub_le ..) ((List.takeWhile_prefix Events.blank).trans inside).length_le
        have len := congrArg List.length empty
        rw [List.length_take, Nat.min_eq_left bound] at len
        exact (Nat.ne_of_gt after len).elim
    · exact .inr (by simp [List.getLast?_append, ends])
  · contradiction

def Ends (m : Mark) := Boundary body m.stop

theorem boundaries (ms : List Mark) (cursor : Nat) (line : Boundary body cursor)
    (ends : ∀ m ∈ ms, Ends body m) :
    ∀ p ∈ flatten fields body cursor ms, terminated (body.take p.1) := by
  induction ms generalizing cursor with
  | nil => exact fun _ => prose_lines _ _ _ _ line
  | cons m ms ih =>
    intro p appear
    rw [flatten, List.mem_append] at appear
    rcases appear with gap | mark
    · exact prose_lines _ _ _ _ line gap
    rcases List.mem_cons.mp mark with rfl | rest
    · simp only
      split
      · exact prefix_end (List.take_prefix ..)
      · exact .inl rfl
    · apply ih _ _ (fun x hx => ends x (by simp [hx])) _ rest
      rcases Nat.le_total cursor m.stop with h | h
      · rw [Nat.max_eq_right h]; exact ends m (by simp)
      · rw [Nat.max_eq_left h]; exact line


def isProse (b : Data) : Bool :=
  match kind b with
  | .Prose => true
  | _ => false

def view (b : Data) : Entry Piece :=
  let p := Piece.mk (source b) (isProse b)
  match b with
  | .Section _ _ n _ _ => .heading n p
  | _ => .plain p

private theorem read_bytes (b : Data) (bs : Bytes) : bytes (view (assign bs b)) = bs := by
  cases b <;> rfl

private theorem read_prose (b : Data) (bs : Bytes) : Render.prose (view (assign bs b)) = isProse b := by
  cases b <;> rfl

def pieces (lo : Nat) (rows : Rows) :=
  (List.zipWith assign (cut body lo (rows.map Prod.fst)).parts (rows.map Prod.snd)).map view

private theorem assigned (lo : Nat) (rows : Rows) :
    (pieces body lo rows).map bytes = (cut body lo (rows.map Prod.fst)).parts := by
  induction rows generalizing lo with
  | nil => rfl
  | cons p rest ih =>
    simp only [pieces, List.map_cons, cut, List.zipWith, read_bytes]
    exact congrArg (_ :: ·) (ih _)

private def stop (lo : Nat) (rows : Rows) := max ((rows.map Prod.fst).head?.getD body.length) lo

private theorem next (p : Nat × Data) (rows : Rows) (lo : Nat) :
    pieces body lo (p :: rows) =
      view (assign ((body.take (stop body lo rows)).drop lo) p.2) ::
      pieces body (stop body lo rows) rows := rfl

private theorem add_prose (prev : Bool) (lo pos : Nat) (b : Data) (rows : Rows)
    (allowed : prev = false)
    (rest : ∀ flag, coalesced flag (pieces body (stop body lo rows) rows)) :
    coalesced prev (pieces body lo ((pos, b) :: rows)) := by
  rw [next, coalesced]
  split
  · exact rest _
  · exact ⟨fun _ => allowed, rest _⟩

private theorem add_mark (prev : Bool) (lo pos : Nat) (b : Data) (rows : Rows)
    (other : isProse b = false)
    (rest : ∀ flag, (flag = true → prev = true ∧ stop body lo rows ≤ lo) →
      coalesced flag (pieces body (stop body lo rows) rows))
    (fits : stop body lo rows ≤ body.length) :
    coalesced prev (pieces body lo ((pos, b) :: rows)) := by
  rw [next, coalesced, read_bytes, read_prose, other]
  split
  · rename_i empty
    apply rest
    have bound : (body.take (stop body lo rows)).length ≤ lo := by simpa using empty
    rw [List.length_take, Nat.min_eq_left fits] at bound
    exact fun h => ⟨h, bound⟩
  · exact ⟨by simp, rest false (by simp)⟩

private theorem gap (lo hi : Nat) : Events.prose fields body lo hi = [] ∨
    ∃ pos b, Events.prose fields body lo hi = [(pos, b)] ∧ lo ≤ pos ∧ pos ≤ hi := by
  simp only [Events.prose]
  split
  · rename_i h
    let g := (body.take hi).drop lo
    have yes : g.any (fun b => !Events.blank b) = true := h.2
    have pos : g.length > 0 := List.length_pos_iff.mpr (by
      intro empty; simp [empty] at yes)
    have len : g.length = min hi body.length - lo := by simp [g]
    have leading := (List.takeWhile_prefix (l := g) Events.blank).length_le
    refine .inr ⟨_, _, rfl, Nat.le_add_right _ _, ?_⟩
    change lo + lineStart (g.takeWhile Events.blank) ≤ hi
    unfold lineStart
    omega
  · exact .inl rfl


/-- If a preceding mark writes nothing, a previous prose flag may
    survive it. In that case the cut has not yet reached the mark's end. -/
private def Clean (cursor : Nat) (rows : Rows) : Prop :=
  coalesced false (pieces body 0 rows) ∧
  ∀ (prev : Bool) (lo pos : Nat) (b : Data), isProse b = false → lo ≤ cursor →
    (prev = true → lo < cursor) →
    coalesced prev (pieces body lo ((pos, b) :: rows))

private theorem starts_prose (cursor pos : Nat) (b : Data) (rows : Rows)
    (start : cursor ≤ pos) (fits : pos ≤ body.length)
    (tail : ∀ lo, lo ≤ pos → ∀ flag, coalesced flag (pieces body (stop body lo rows) rows)) :
    Clean body cursor ((pos, b) :: rows) := by
  refine ⟨add_prose body false 0 pos b rows rfl (tail 0 (Nat.zero_le _)), ?_⟩
  intro prev lo i prior other before strict
  have endAt : stop body lo ((pos, b) :: rows) = pos :=
    Nat.max_eq_left (Nat.le_trans before start)
  apply add_mark body _ _ _ _ _ other _ (Nat.le_trans (Nat.le_of_eq endAt) fits)
  intro flag carried
  rw [endAt] at carried ⊢
  exact add_prose body flag _ _ _ _ (by cases flag <;> simp_all <;> omega) (tail pos (Nat.le_refl _))

def Bounded (m : Mark) : Prop := m.start < m.stop ∧ m.stop ≤ body.length

private theorem clean (ms : List Mark) (cursor : Nat) (initial : cursor ≤ body.length)
    (valid : ∀ m ∈ ms, Bounded body m) : Clean body cursor (flatten fields body cursor ms) := by
  induction ms generalizing cursor with
  | nil =>
    rw [flatten]
    rcases gap fields body cursor body.length with empty | ⟨pos, text, eq, start, fits⟩
    · rw [empty]
      refine ⟨trivial, ?_⟩
      intro prev lo i b other before _
      apply add_mark body _ _ _ _ _ other
      · exact fun _ _ => trivial
      · exact Nat.max_le.mpr ⟨Nat.le_refl _, Nat.le_trans before initial⟩
    · rw [eq]
      exact starts_prose body _ _ _ _ start fits (fun _ _ _ => trivial)
  | cons m ms ih =>
    obtain ⟨positive, fits⟩ := valid m (by simp)
    have bound : max cursor m.stop ≤ body.length := Nat.max_le.mpr ⟨initial, fits⟩
    have rest := (ih _ bound (fun x hx => valid x (by simp [hx]))).2
    have other : isProse (marked fields m) = false := by
      cases m with | mk _ _ what => cases what <;> rfl
    have inRange : m.start ≤ body.length := by omega
    let hi := lineStart (body.take m.start)
    have inside : hi < m.stop := Nat.lt_of_le_of_lt
      (Nat.le_trans (Nat.sub_le _ _) (List.length_take_le _ _)) positive
    rw [flatten, ite_eq_left inRange]
    rcases gap fields body cursor hi with empty | ⟨pos, text, eq, start, before⟩
    · rw [empty, List.nil_append]
      refine ⟨rest false _ _ _ other (Nat.zero_le _) (by simp), ?_⟩
      intro prev lo i b old le strict
      apply add_mark body _ _ _ _ _ old
      · intro flag carried
        apply rest _ _ _ _ other
        · change max hi lo ≤ max cursor m.stop
          omega
        · intro yes
          exact Nat.lt_of_le_of_lt (carried yes).2 (Nat.lt_of_lt_of_le
            (strict (carried yes).1) (Nat.le_max_left _ _))
      · change max hi lo ≤ body.length
        omega
    · rw [eq, List.cons_append, List.nil_append]
      apply starts_prose body _ _ _ _ start (by omega)
      intro lo le flag
      apply rest _ _ _ _ other
      · change max hi lo ≤ max cursor m.stop
        omega
      · change flag = true → max hi lo < max cursor m.stop
        omega


/-- Maximal prose follows from the emitted mark between successive gaps.
    It still holds when a cut at an earlier offset writes no bytes. -/
theorem maximal (ms : List Mark) (valid : ∀ m ∈ ms, Bounded body m) :
    coalesced false ((blocks body (flatten fields body 0 ms)).map view) :=
  (clean fields body ms 0 (Nat.zero_le _) valid).1

/-- The caller no longer supplies flat rows, source assignments, line
    cuts or maximal prose. Byte counts cover source assignment and final
    rendering only, excluding metadata, normalization and parser storage. -/
theorem roundtrip (doc : List Fragment)
    (visible : body.any (fun b => !Events.blank b) = true)
    (validMarks : ∀ m ∈ doc.flatMap emitted, Bounded body m)
    (ends : ∀ m ∈ doc.flatMap emitted, Ends body m) :
    let rows := flatten fields body 0 (marks (doc.flatMap events))
    let tree := assemble .empty ((blocks body rows).map view)
    Exact tree body ∧ (cut body 0 (rows.map Prod.fst)).copied + (render tree).2.copied =
      2 * body.length := by
  rw [top_level]
  let ms := doc.flatMap emitted
  apply body_roundtrip body (List.map Prod.fst (flatten fields body 0 ms)) _
  · simpa using Events.nonempty fields body ms visible
  · simpa using Events.valid fields body ms 0
  · simpa using boundaries fields body ms 0 (by exact .inl (.inl rfl)) ends
  · exact assigned body 0 _
  · exact maximal fields body ms validMarks


/-- Blank-only bodies with no emitted constructs are the documented
    exception. There are no source fields and nothing to write. -/
theorem blank_body (doc : List Fragment) (quiet : doc.flatMap emitted = [])
    (empty : body.any (fun b => !Events.blank b) = false) :
    let rows := flatten fields body 0 (marks (doc.flatMap events))
    rows = [] ∧ Exact (assemble .empty ((blocks body rows).map view)) [] := by
  rw [top_level, quiet]
  have none : flatten fields body 0 [] = [] := by simp [flatten, Events.prose, empty]
  rw [none]
  exact ⟨rfl, no_blocks⟩

/-- Frontmatter is supplied by the separate YAML layer. Its prefix
    includes the blank lines before the body, so the remainder is empty
    or has a nonblank byte. -/
theorem with_header (text : Bytes) (o : Sources.Opening) (doc : List Fragment)
    (fits : o.stop ≤ text.length)
    (split : text.drop o.stop = [] ∨ (terminated (text.take o.stop) ∧
      (text.drop o.stop).any (fun b => !Events.blank b) = true))
    (ranges : ∀ m ∈ doc.flatMap emitted, Bounded (text.drop o.stop) m)
    (ends : ∀ m ∈ doc.flatMap emitted, Ends (text.drop o.stop) m) :
    let rest := text.drop o.stop
    let rows := flatten fields rest 0 (marks (doc.flatMap events))
    let header := Forest.leaf .empty (Piece.mk (text.take o.stop) false)
    let tree := assemble header ((blocks rest rows).map view)
    Exact tree text ∧ (inputs text (some o) (rows.map Prod.fst)).sources.copied +
      (render tree).2.copied = 2 * text.length := by
  rw [top_level]
  let ms := doc.flatMap emitted
  let rest := text.drop o.stop
  apply header_roundtrip text o ((flatten fields rest 0 ms).map Prod.fst) _ fits
  · intro missing
    rcases split with done | visible
    · exact done
    · exact (Events.nonempty fields rest ms visible.2 (by simpa using missing)).elim
  · simpa [rest] using Events.valid fields rest ms 0
  · intro present
    rcases split with none | visible
    · have noMarks : ms = [] := by
        apply List.eq_nil_iff_forall_not_mem.mpr
        intro m mem
        obtain ⟨positive, hi⟩ := ranges m mem
        simp [none] at hi
        omega
      simp [rest, none, noMarks, flatten, Events.prose] at present
    · exact visible.1
  · simpa using boundaries fields rest ms 0 (.inl (.inl rfl)) ends
  · exact assigned rest 0 _
  · exact maximal fields rest ms ranges

end Runvil.Markdown.Roundtrip
