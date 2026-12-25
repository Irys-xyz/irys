import Std

/- One canonical held run and its overlapping local proof. Heights are
   mathematical naturals below the machine saturation limit. -/
namespace IngressSweep

structure Config where
  depth : Nat
  expiry : Nat

structure Proof where
  anchor : Nat
  width : Nat
  deriving DecidableEq

inductive Build where
  | idle
  | folding (width : Nat)
  | signed (proof : Proof)
  | committed (proof : Proof)
  deriving DecidableEq

structure State where
  tip : Nat
  migrated : Nat
  txMigrated : Bool
  promoted : Bool
  cached : Bool
  held : Bool
  stored : Option Proof
  flight : Build
  deriving DecidableEq

def floor (c : Config) (tip : Nat) := tip + 1 - c.expiry
def signing (c : Config) (tip : Nat) := tip + c.depth - c.expiry

def advance_tip (s : State) (delta : Nat) := {s with tip := s.tip + delta}

def advance_migrated (s : State) (delta : Nat) (tx : Bool) :=
  {s with migrated := min s.tip (s.migrated + delta), txMigrated := s.txMigrated || tx}

-- A reorg above the migrated prefix can change promotion and placement.
def reorg (s : State) (height : Nat) (promoted held : Bool) :=
  {s with tip := max s.migrated height, promoted, held}

def fresh (c : Config) (s : State) (p : Proof) : Bool :=
  decide (floor c s.tip ≤ p.anchor ∧ s.migrated ≤ p.anchor + c.expiry / 2)

-- Eligibility when the cursor visits this range, independently of available
-- signature budget or whether an index-lagged signer can start.
def sweep_tick (c : Config) (s : State) : Bool :=
  s.cached && s.held && !s.promoted && !s.stored.any (fresh c s)

def start_build (c : Config) (s : State) (width : Nat) : State :=
  if sweep_tick c s && s.flight == .idle && decide (signing c s.tip ≤ s.migrated)
  then {s with flight := .folding width} else s

def finish_fold (c : Config) (s : State) : State :=
  match s.flight with
  | .folding width =>
    if signing c s.tip ≤ s.migrated
    then {s with flight := .signed ⟨s.migrated, width⟩}
    else {s with flight := .idle}
  | _ => s

-- Overlapping ranges with a common start. A live wider proof wins.
def replace (c : Config) (tip : Nat) (p old : Proof) : Bool :=
  decide (old.anchor < floor c tip ∨
    (p.width = old.width ∧ old.anchor + c.expiry / 2 < p.anchor) ∨
    (old.width < p.width ∧ old.anchor ≤ p.anchor))

-- The tip is sampled before opening the cache transaction. Membership and
-- competing proofs are checked against the actual row inside the transaction.
def store_proof (c : Config) (sampledTip : Nat) (s : State) : State :=
  match s.flight with
  | .signed p =>
    if s.cached && decide (signing c sampledTip ≤ p.anchor) &&
        s.stored.all (replace c sampledTip p)
    then {s with stored := some p, flight := .committed p}
    else {s with flight := .idle}
  | _ => s

-- The live check does not write to the database after the commit.
def publish (c : Config) (s : State) : State × Bool :=
  match s.flight with
  | .committed p => ({s with flight := .idle},
      decide (signing c s.tip ≤ p.anchor ∧ floor c s.tip ≤ p.anchor))
  | _ => (s, false)

def prune (s : State) : State := {s with cached := false, stored := none}

theorem normal_lag_includable (c : Config) (s : State)
    (window : c.expiry > c.depth + 1) (lag : s.tip - s.migrated ≤ c.depth) :
    floor c s.tip ≤ s.migrated := by
  unfold floor
  omega

theorem signed_includable (c : Config) (s : State) (w : Nat) (p : Proof)
    (depth : 0 < c.depth) (busy : s.flight = .folding w)
    (signed : (finish_fold c s).flight = .signed p) :
    p.anchor = s.migrated ∧ floor c s.tip ≤ p.anchor := by
  simp only [finish_fold, busy] at signed
  split at signed
  · next h =>
      simp at signed
      subst p
      unfold signing at h
      unfold floor
      exact ⟨rfl, by dsimp; omega⟩
  · contradiction

theorem stalled_after_fold (c : Config) (s : State) (w : Nat)
    (busy : s.flight = .folding w) (lag : s.migrated < signing c s.tip) :
    (finish_fold c s).flight = .idle := by
  simp [finish_fold, busy, Nat.not_le.mpr lag]

theorem jump_after_store (c : Config) (s : State) (p : Proof) (delta : Nat)
    (committed : s.flight = .committed p)
    (lag : p.anchor < signing c (s.tip + delta)) :
    let result := publish c (advance_tip s delta)
    result.2 = false ∧ result.1.stored = s.stored ∧ result.1.cached = s.cached := by
  simp [publish, advance_tip, committed, Nat.not_le.mpr lag]

theorem pruned_stays_absent (c : Config) (s : State) (tip : Nat) :
    (store_proof c tip (prune s)).stored = none ∧
    (publish c (prune s)).1.stored = none := by
  cases h : s.flight <;> simp [store_proof, publish, prune, h]

theorem live_wider_wins (c : Config) (s : State) (tip : Nat) (p old : Proof)
    (busy : s.flight = .signed p) (stored : s.stored = some old)
    (live : floor c tip ≤ old.anchor) (wider : p.width < old.width) :
    (store_proof c tip s).stored = some old := by
  simp [store_proof, busy, stored, replace, Nat.not_lt.mpr live, Nat.ne_of_lt wider,
    Nat.not_lt.mpr (Nat.le_of_lt wider)]

theorem expired_eligible (c : Config) (s : State) (p : Proof)
    (cached : s.cached) (held : s.held) (unpromoted : s.promoted = false)
    (stored : s.stored = some p) (dead : p.anchor < floor c s.tip) :
    sweep_tick c s = true := by
  simp [sweep_tick, cached, held, unpromoted, stored, fresh, Nat.not_le.mpr dead]

-- Under the node's configured bound, normal lag permits signing. Once
-- refreshed, no number of further ticks at these heights can start a build.
theorem stable_after_refresh (c : Config) (s : State) (w : Nat)
    (window : c.expiry > 2 * c.depth) (lag : s.tip - s.migrated = c.depth)
    (refreshed : s.stored = some ⟨s.migrated, w⟩) :
    signing c s.tip ≤ s.migrated ∧ sweep_tick c s = false ∧
    ∀ n : Nat, Nat.repeat (fun t => start_build c t w) n s = s := by
  have live : floor c s.tip ≤ s.migrated := by unfold floor; omega
  have quiet : sweep_tick c s = false := by
    simp [sweep_tick, refreshed, fresh, live]
  refine ⟨by unfold signing; omega, quiet, ?_⟩
  intro n
  induction n with
  | zero => rfl
  | succ n ih =>
    rw [Nat.repeat, ih]
    simp [start_build, quiet]

-- At a stable tip, a stale or absent same-range proof cannot keep losing
-- the replacement comparison and cause another identical signature.
theorem same_range_refresh (c : Config) (s : State) (w : Nat)
    (window : c.expiry > 2 * c.depth) (lag : s.tip - s.migrated = c.depth)
    (idle : s.flight = .idle) (due : sweep_tick c s = true)
    (same : ∀ old, s.stored = some old → old.width = w) :
    let built := finish_fold c (start_build c s w)
    let result := publish c (store_proof c s.tip built)
    result.2 = true ∧ result.1.stored = some ⟨s.migrated, w⟩ ∧
      sweep_tick c result.1 = false := by
  have live : floor c s.tip ≤ s.migrated := by unfold floor; omega
  have ready : signing c s.tip ≤ s.migrated := by unfold signing; omega
  have eligible := due
  simp only [sweep_tick, Bool.and_eq_true, Bool.not_eq_true'] at eligible
  have cached := eligible.1.1.1
  have accept : s.stored.all (replace c s.tip ⟨s.migrated, w⟩) = true := by
    cases eq : s.stored with
    | none => rfl
    | some old =>
      have stale := eligible.2
      simp [eq, fresh] at stale
      simp [replace, same old eq]
      omega
  simp [start_build, due, idle, ready, finish_fold, store_proof, cached, accept,
    publish, live]
  simp [sweep_tick, fresh, live]

theorem migrated_prefix_survives_reorg (c : Config) (s : State) (delta height : Nat)
    (tx promoted held : Bool) :
    let next := reorg (advance_migrated s delta tx) height promoted held
    next.migrated ≤ next.tip ∧ (s.txMigrated → next.txMigrated) ∧
      (promoted → sweep_tick c next = false) := by
  simp [reorg, advance_migrated, sweep_tick]
  grind

-- With the old tip-based margin the sweep asks for the same signature
-- indefinitely while the store rejects it as inside the migrated margin.
theorem old_margin_loop :
    let c : Config := ⟨3, 7⟩
    let old : Proof := ⟨6, 1⟩
    let s : State := ⟨10, 7, true, false, true, true, some old, .idle⟩
    s.tip > old.anchor + c.expiry / 2 ∧ sweep_tick c s = false ∧
      store_proof c s.tip (finish_fold c {s with flight := .folding 1}) = s := by decide

-- A tip-floor-only check permits a proof the very next block must reject.
theorem old_floor_gap :
    let c : Config := ⟨3, 7⟩
    let s : State := ⟨10, 7, true, false, true, true, some ⟨3, 1⟩, .idle⟩
    s.tip - c.expiry ≤ 3 ∧ 3 < floor c s.tip ∧ sweep_tick c s = true := by decide

end IngressSweep
