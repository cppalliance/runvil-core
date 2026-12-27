import Runvil.«crates-engine».«runvil-vfs».src.real.Remove
import Runvil.«crates-engine».«runvil-vfs».src.real.JoinVirtual

/-!
Real removal with the extracted no-follow route, including lexical checks
and containment of the parent. A canonical non-root virtual path has at
least one plain name. A link is modeled by symlink_metadata reporting a
non-directory, with dirLink identifying platforms requiring remove_dir.
These theorems concern the deletion request, not what a racing host does.
-/
namespace Runvil.EntryRemoval
open RealRemove
open NoFollow (Path Component)

variable {E : Type} (platform : JoinVirtual.Platform E) (fs : Fs E)

def routed : Fs E :=
  { fs with resolve := fun root s =>
      (JoinVirtual.resolveNoFollow platform root s).1.mapError Error.other }

theorem route (mount : Path) (s : String) :
    (routed platform fs).resolve (some mount) s =
      rootedResolve mount s ((JoinVirtual.joinVirtual platform mount s).1.mapError Error.other)
        (Contain.resolver platform.os) := by
  simp only [routed, JoinVirtual.resolveNoFollow, JoinVirtual.resolveWith, rootedResolve,
    JoinVirtual.resolveCandidate]
  cases (JoinVirtual.joinVirtual platform mount s).1 <;> rfl

/-- No assumption about the resolver route or even the host's treatment
of ordinary names is needed for the weak prefix check. -/
theorem contained (mount : Path) (ro : Bool) (s : String) (recursive : Bool)
    (op : Operation) (path : Path)
    (issued : .delete op path ∈
      (remove (routed platform fs) ⟨some mount, ro⟩ s recursive []).2) :
    ro = false ∧ s ≠ "/" ∧ mount <+: path ∧
      ∃ m, fs.stat path = .ok m ∧ (op = .dirAll ↔ m.directory = true ∧ recursive = true) :=
  rooted_delete _ s recursive mount ro _ _ (route platform fs mount s) op path issued

variable (mount : Path) (s : String) (recursive : Bool)

/-- A rooted deletion strictly below the mount preserves the requested
leaf even when a link in an ancestor changes the entire parent path. -/
theorem leaf (prefixes : Path) (name : Component)
    (input : JoinVirtual.segments s = prefixes ++ [name])
    (valid : JoinVirtual.Valid platform (JoinVirtual.segments s))
    (push : ∀ p x, platform.parts x = [.normal] → platform.os.push p x = p ++ [x])
    (op : Operation) (path : Path)
    (issued : .delete op path ∈
      (remove (routed platform fs) ⟨some mount, false⟩ s recursive []).2) :
    ∃ base, (Contain.contain platform.os mount (mount ++ prefixes) s).result = .ok base ∧
      path = base ++ [name] ∧ mount <+: base ∧ mount.length < path.length := by
  have nonroot := (contained platform fs mount false s recursive op path issued).2.1
  let target := mount ++ prefixes
  have diff : target ++ [name] ≠ mount := by
    intro eq
    have len := congrArg List.length eq
    simp [target] at len
  have joined := JoinVirtual.joined platform .entry mount s valid push
  rw [input, ← List.append_assoc] at joined
  change _ = (NoFollow.containNoFollow (Contain.resolver platform.os) mount (target ++ [name]) s []).1 at joined
  have result := NoFollow.parent_only (Contain.resolver platform.os) mount s target name diff
  cases h : (Contain.contain platform.os mount target s).result with
  | error e =>
    have no : (routed platform fs).resolve (some mount) s = .error (.other e) := by
      simp only [routed, JoinVirtual.resolveNoFollow, joined, result,
        Contain.resolver, h, Except.mapError]
    rw [resolution_error _ _ _ _ nonroot _ no] at issued
    simp at issued
  | ok base =>
    have inside := Contain.contained platform.os mount s target base h
    have last := List.IsPrefix.trans inside (List.prefix_append base [name])
    have yes : (routed platform fs).resolve (some mount) s = .ok (base ++ [name]) := by
      simp only [routed, JoinVirtual.resolveNoFollow, joined, result,
        Contain.resolver, h, last, ↓reduceIte, Except.mapError]
    cases stat : (routed platform fs).stat (base ++ [name]) with
    | error e =>
      rw [metadata_error _ _ _ _ nonroot _ yes _ stat] at issued
      simp at issued
    | ok m =>
      rw [delete_exact _ _ _ _ nonroot _ yes _ stat] at issued
      simp at issued
      refine ⟨base, rfl, issued.2, inside, ?_⟩
      rw [issued.2, List.length_append, List.length_singleton]
      exact Nat.lt_succ_of_le inside.length_le

/-- Dangling final links are removed as links. Recursive mode cannot
choose remove_dir_all for these entries, even for directory links. -/
theorem dangling (parent : Path) (name : Component)
    (nonroot : s ≠ "/") (valid : JoinVirtual.Valid platform (JoinVirtual.segments s))
    (push : ∀ p x, platform.parts x = [.normal] → platform.os.push p x = p ++ [x])
    (splitPath : mount ++ JoinVirtual.segments s = parent ++ [name])
    (different : parent ++ [name] ≠ mount) (absent : platform.os.exists (parent ++ [name]) = false)
    (linked : platform.os.metadataOK (parent ++ [name]) = true)
    (base : Path) (resolved : (Contain.contain platform.os mount parent s).result = .ok base)
    (dirLink : Bool) (stat : fs.stat (base ++ [name]) = .ok ⟨false, dirLink⟩) :
    let real := base ++ [name]
    let op := if dirLink then Operation.dir else Operation.file
    remove (routed platform fs) ⟨some mount, false⟩ s recursive [] =
      (((fs.remove op real).mapError (fs.mapIo s), ⟨some mount, false⟩),
       [.resolveNoFollow s, .symlinkMetadata real, .delete op real]) := by
  have joined := (JoinVirtual.dangling_final platform mount s parent name valid push
    splitPath different absent linked base resolved).2
  have ready : (routed platform fs).resolve (some mount) s = .ok (base ++ [name]) := by
    simp [routed, joined, Except.mapError]
  exact delete_exact _ _ _ _ nonroot _ ready ⟨false, dirLink⟩ stat

end Runvil.EntryRemoval
