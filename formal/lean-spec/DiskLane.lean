import Std

/- One funded, unoccupied offset with pending entropy and a successful sync.
   Each step is one lock acquisition, observation or release. -/
namespace DiskLane

inductive Occupy where
  | start
  | read (disk : Bool)
  | locked (disk : Bool)
  | done (queued : Bool)
  deriving DecidableEq

inductive Sync where
  | publish
  | remove
  | done
  deriving DecidableEq

structure State where
  occ : Occupy
  sync : Sync
  deriving DecidableEq

def initial : State := ⟨.start, .publish⟩

-- The interval label becomes visible at publication. Pending stays visible
-- until the exact entry is removed. Both observations can be true together.
def occupy (s : State) : Option State :=
  match s.occ with
  | .start => some {s with occ := .read (s.sync != .publish)}
  | .read disk => some {s with occ := .locked disk}
  | .locked disk => some {s with occ := .done (disk || s.sync != .done)}
  | .done _ => none

def sync (gap : Bool) (s : State) : Option State :=
  match s.sync, s.occ with
  | .publish, .read _ => if gap then some {s with sync := .remove} else none
  | .publish, _ => some {s with sync := .remove}
  | .remove, .locked _ => none
  | .remove, _ => some {s with sync := .done}
  | .done, _ => none

inductive Reach (gap : Bool) : State → Prop where
  | init : Reach gap initial
  | writer : Reach gap s → occupy s = some t → Reach gap t
  | flush : Reach gap s → sync gap s = some t → Reach gap t

def safe (s : State) : Bool :=
  match s.occ with
  | .start => true
  | .read disk => disk || s.sync == .publish
  | .locked disk => disk || s.sync != .done
  | .done queued => queued

private theorem preserves (s : State) (h : safe s = true) :
    (occupy s).all safe = true ∧ (sync false s).all safe = true := by
  obtain ⟨o, f⟩ := s
  cases o <;> cases f <;> simp_all [safe, occupy, sync]

theorem invariant {s : State} (h : Reach false s) : safe s = true := by
  induction h with
  | init => rfl
  | writer _ step ih => simpa [step] using (preserves _ ih).1
  | flush _ step ih => simpa [step] using (preserves _ ih).2

theorem no_lost_entropy {s : State} (h : Reach false s) : s.occ ≠ .done false := by
  intro missed
  have good := invariant h
  simp [safe, missed] at good

-- Either both actors have finished or some lock/operation can progress.
theorem deadlock_free (s : State) (w : occupy s = none) (f : sync false s = none) :
    (∃ queued, s.occ = .done queued) ∧ s.sync = .done := by
  obtain ⟨o, p⟩ := s
  cases o <;> cases p <;> simp_all [occupy, sync]

-- Read the stale label, let sync publish and remove, then lock and miss.
theorem old_gap_loses_entropy : Reach true ⟨.done false, .done⟩ := by
  have h₁ : Reach true ⟨.read false, .publish⟩ := .writer .init rfl
  have h₂ : Reach true ⟨.read false, .remove⟩ := .flush h₁ rfl
  have h₃ : Reach true ⟨.read false, .done⟩ := .flush h₂ rfl
  have h₄ : Reach true ⟨.locked false, .done⟩ := .writer h₃ rfl
  exact .writer h₄ rfl

end DiskLane
