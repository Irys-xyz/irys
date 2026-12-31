import Std

namespace Tree
variable {α : Type}

-- Distinct tags and fixed field widths allow us to model encoded preimages
-- as constructors. Only the two comparisons in the proof need no collisions.
inductive Input (α : Type) where
  | node (left right : α)
  | size (bytes chunk segments : Nat)

def commitment (hash : Input α → α) (root : α) (size chunk segments : Nat) : α :=
  hash (.node root (hash (.size size chunk segments)))

def noCollision (hash : Input α → α) (a b : Input α) : Prop :=
  hash a = hash b → a = b

theorem size_unique (hash : Input α → α)
    (r r' : α) (n n' c c' s s' : Nat)
    (outer : noCollision hash (.node r (hash (.size n c s))) (.node r' (hash (.size n' c' s'))))
    (inner : noCollision hash (.size n c s) (.size n' c' s'))
    (h : commitment hash r n c s = commitment hash r' n' c' s') :
    r = r' ∧ n = n' ∧ c = c' ∧ s = s' := by
  obtain ⟨roots, witnesses⟩ := Input.node.inj (outer h)
  exact ⟨roots, Input.size.inj (inner witnesses)⟩

variable (node : α → α → α)

-- The left length is a power of two strictly below the total, and the
-- next power is at least the total. This is the RFC 6962 split.
inductive RFC : List α → α → Prop where
  | leaf (x) : RFC [x] x
  | branch {xs ys l r} (k : Nat) : RFC xs l → RFC ys r →
      xs.length = 2^k → 0 < ys.length → ys.length ≤ xs.length →
      RFC (xs ++ ys) (node l r)

-- Skip empty slots, retaining each occupied level explicitly.
abbrev Frontier (α : Type) := List (Nat × α)

def carry (k : Nat) (x : α) : Frontier α → Frontier α
  | [] => [(k, x)]
  | (i, y) :: rest =>
      if k = i then carry (k+1) (node y x) rest else (k, x) :: (i, y) :: rest

def stream (xs : List α) : Frontier α :=
  xs.foldl (fun peaks x => carry node 0 x peaks) []

def foldRight (acc : α) : Frontier α → α
  | [] => acc
  | (_, left) :: rest => foldRight (node left acc) rest

def finish : Frontier α → Option α
  | [] => none
  | (_, x) :: rest => some (foldRight node x rest)

-- The newest peak is first. Older peaks have strictly higher levels.
inductive Valid : Nat → Frontier α → List α → Prop where
  | empty (k) : Valid k [] []
  | peak {k i x xs rest ys} : k ≤ i → RFC node xs x → xs.length = 2^i →
      Valid (i+1) rest ys → Valid k ((i, x) :: rest) (ys ++ xs)

theorem carry_valid {k peaks xs x ys}
    (v : Valid node k peaks xs) (t : RFC node ys x) (len : ys.length = 2^k) :
    Valid node 0 (carry node k x peaks) (xs ++ ys) := by
  induction v generalizing x ys with
  | empty k =>
    simp only [carry]
    exact .peak (Nat.zero_le _) t len (.empty _)
  | @peak k i y zs rest older bound tree size tail ih =>
    rw [carry]
    split
    · next eq =>
        subst i
        rw [List.append_assoc]
        apply ih (.branch k tree t size (by rw [len]; exact Nat.pow_pos (by decide)) (by omega))
        rw [List.length_append, Nat.pow_succ]
        omega
    · next ne =>
        exact .peak (Nat.zero_le _) t len (.peak (by omega) tree size tail)

theorem stream_valid (xs : List α) : Valid node 0 (stream node xs) xs := by
  suffices ∀ (seen : List α) peaks, Valid node 0 peaks seen →
      Valid node 0 (xs.foldl (fun acc x => carry node 0 x acc) peaks) (seen ++ xs) by
    exact this [] [] (.empty _)
  induction xs with
  | nil => intros; simp_all
  | cons x xs ih =>
    intro seen peaks h
    rw [List.foldl_cons]
    simpa using ih (seen ++ [x]) _ (carry_valid node h (.leaf x) rfl)

theorem fold_valid {k peaks xs x ys}
    (v : Valid node k peaks xs) (t : RFC node ys x)
    (pos : 0 < ys.length) (len : ys.length ≤ 2^k) :
    RFC node (xs ++ ys) (foldRight node x peaks) := by
  induction v generalizing x ys with
  | empty => simpa [foldRight]
  | @peak k i y zs rest older bound tree size tail ih =>
    have le : ys.length ≤ zs.length :=
      size.symm ▸ Nat.le_trans len (Nat.pow_le_pow_right (by decide) bound)
    rw [foldRight, List.append_assoc]
    apply ih (.branch i tree t size pos le)
    · rw [List.length_append]; omega
    · rw [List.length_append, Nat.pow_succ]
      omega

theorem streaming_rfc (xs : List α) (nonempty : xs ≠ []) :
    ∃ root, finish node (stream node xs) = some root ∧ RFC node xs root := by
  generalize eq : stream node xs = peaks
  have v : Valid node 0 peaks xs := eq ▸ stream_valid node xs
  cases v with
  | empty => contradiction
  | @peak _ i y zs rest older bound tree size tail =>
    refine ⟨_, rfl, fold_valid node tail tree ?_ ?_⟩
    · rw [size]; exact Nat.pow_pos (by decide)
    · rw [size, Nat.pow_succ]; omega

theorem rfc_unique {xs ys a b} (first : RFC node xs a) (second : RFC node ys b)
    (same : xs = ys) : a = b := by
  induction first generalizing ys b with
  | leaf x =>
    cases second with
    | leaf => simpa using same
    | branch k _ _ size pos _ =>
      have len := congrArg List.length same
      simp only [List.length_cons, List.length_nil, List.length_append] at len
      have := Nat.pow_pos (by decide : 0 < 2) (n := k)
      omega
  | @branch xs zs l r k left right size pos bound ihl ihr =>
    have len := congrArg List.length same
    cases second with
    | leaf =>
      simp only [List.length_append, List.length_cons, List.length_nil] at len
      have := Nat.pow_pos (by decide : 0 < 2) (n := k)
      omega
    | @branch us vs l' r' j left' right' size' pos' bound' =>
      simp only [List.length_append] at len
      have equal : xs.length = us.length := by
        rcases Nat.lt_trichotomy k j with lt | eq | gt
        · have h := Nat.pow_le_pow_right (by decide : 0 < 2) (Nat.succ_le_of_lt lt)
          rw [Nat.pow_succ] at h
          omega
        · subst j
          omega
        · have h := Nat.pow_le_pow_right (by decide : 0 < 2) (Nat.succ_le_of_lt gt)
          rw [Nat.pow_succ] at h
          omega
      obtain ⟨eqL, eqR⟩ := List.append_inj same equal
      rw [ihl left' eqL, ihr right' eqR]

theorem streaming_equivalent (xs : List α) (root : α) (nonempty : xs ≠ [])
    (spec : RFC node xs root) :
    finish node (stream node xs) = some root := by
  obtain ⟨_, done, actual⟩ := streaming_rfc node xs nonempty
  rw [done, rfc_unique node actual spec rfl]

end Tree
