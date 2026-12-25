import Std

namespace Packing

structure Identity where
  partition : Nat
  miner : Nat
  packing : Nat
  deriving DecidableEq

structure Snapshot where
  assignment : Option Identity
  generation : Nat
  deriving DecidableEq

structure State where
  live : Snapshot
  body : Option Identity
  queued : Option Identity
  packed : Option Identity
  reader : Snapshot
  copied : Option Identity

def initial : State := ⟨⟨none, 0⟩, none, none, none, ⟨none, 0⟩, none⟩

-- A reassignment invalidates a reader even on a round trip. A slot-only
-- transition may keep entropy for the same identity.
def assign_module (s : State) (next : Option Identity) : State :=
  { s with
    live := ⟨next, s.live.generation + 1⟩,
    body := if s.live.assignment = next then s.body else none }

def queue_pack_job (s : State) : State := {s with queued := s.live.assignment}

def run_pack_job (s : State) : State :=
  { s with packed := if s.queued = s.live.assignment then s.queued else none,
           queued := none }

-- The assignment guard and enqueue are one critical section.
def write_entropy_chunk (s : State) : State :=
  if s.packed = s.live.assignment then { s with body := s.packed } else s

def begin_read (s : State) : State := {s with reader := s.live, copied := none}

-- May also model a checksum reload after the first validation.
def copy_body (s : State) : State := {s with copied := s.body}

def serve_chunk (s : State) : Option (Identity × Identity) :=
  if s.reader = s.live then do
    return (← s.reader.assignment, ← s.copied)
  else none

inductive Reach : State → Prop where
  | init : Reach initial
  | assign : Reach s → Reach (assign_module s next)
  | queue : Reach s → Reach (queue_pack_job s)
  | run : Reach s → Reach (run_pack_job s)
  | write : Reach s → Reach (write_entropy_chunk s)
  | beginRead : Reach s → Reach (begin_read s)
  | copyBody : Reach s → Reach (copy_body s)

def Inv (s : State) : Prop :=
  (s.body = none ∨ s.body = s.live.assignment) ∧
  s.reader.generation ≤ s.live.generation ∧
  (s.reader = s.live → s.copied = none ∨ s.copied = s.live.assignment)

theorem invariant {s : State} (h : Reach s) : Inv s := by
  induction h with
  | init => simp [Inv, initial]
  | @assign s next _ ih =>
    obtain ⟨body, gen, _⟩ := ih
    have stale : s.reader ≠ ⟨next, s.live.generation + 1⟩ := by
      intro eq
      rw [eq] at gen
      simp at gen
      omega
    simp only [Inv, assign_module, stale, false_implies, and_true]
    exact ⟨by split <;> simp_all, by omega⟩
  | queue _ ih | run _ ih => exact ih
  | write _ ih =>
    unfold write_entropy_chunk
    split
    · exact ⟨Or.inr (by assumption), ih.2⟩
    · exact ih
  | beginRead _ ih => exact ⟨ih.1, Nat.le_refl _, fun _ => .inl rfl⟩
  | copyBody _ ih => exact ⟨ih.1, ih.2.1, fun _ => ih.1⟩

theorem write_matches {s : State} (h : Reach s) (id : Identity)
    (written : (write_entropy_chunk s).body = some id) : s.live.assignment = some id := by
  have inv := (invariant (.write h)).1
  have same : (write_entropy_chunk s).live = s.live := by unfold write_entropy_chunk; split <;> rfl
  rw [written, same] at inv
  exact (inv.resolve_left (by simp)).symm

theorem serve_matches {s : State} (h : Reach s) (label bytes : Identity)
    (served : serve_chunk s = some (label, bytes)) :
    label = bytes ∧ s.live.assignment = some label := by
  have inv := (invariant h).2.2
  by_cases current : s.reader = s.live
  · rcases inv current with empty | valid
    · simp [serve_chunk, current, empty] at served
    · cases eq : s.live.assignment <;> simp_all [serve_chunk] <;> grind
  · simp [serve_chunk, current] at served

-- A hash-only check accepts bytes for different iterations.
def oldWrite (s : State) : State :=
  if s.packed.map Identity.partition = s.live.assignment.map Identity.partition
  then {s with body := s.packed} else s

theorem old_write_mismatch :
    let a : Identity := ⟨7, 3, 1⟩
    let b : Identity := ⟨7, 3, 2⟩
    let s := assign_module (run_pack_job (queue_pack_job (assign_module initial (some a)))) (some b)
    Reach s ∧ (oldWrite s).body = some a ∧ s.live.assignment = some b ∧
      a ≠ b ∧ (write_entropy_chunk s).body = none := by
  exact ⟨.assign (.run (.queue (.assign .init))), rfl, rfl, by decide, rfl⟩

-- The old value-only reader check misses a switch away and back.
theorem round_trip :
    let a : Identity := ⟨7, 3, 1⟩
    let b : Identity := ⟨8, 4, 1⟩
    let other := assign_module (begin_read (assign_module initial (some a))) (some b)
    let s := assign_module (copy_body (write_entropy_chunk (run_pack_job (queue_pack_job other)))) (some a)
    Reach s ∧ s.reader.assignment = s.live.assignment ∧ s.copied = some b ∧
      s.copied ≠ s.reader.assignment ∧ serve_chunk s = none := by
  exact ⟨.assign (.copyBody (.write (.run (.queue (.assign (.beginRead (.assign .init))))))),
    rfl, rfl, by decide, rfl⟩

end Packing
