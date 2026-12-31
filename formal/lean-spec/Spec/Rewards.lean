import Std

namespace Rewards

def floorSum (pool total : Nat) (weights : List Nat) : Nat :=
  (weights.map (fun w => pool * w / total)).sum

def residue (pool total : Nat) (weights : List Nat) : Nat :=
  (weights.map (fun w => pool * w % total)).sum

theorem division (p d : Nat) (ws : List Nat) :
    d * floorSum p d ws + residue p d ws = p * ws.sum := by
  induction ws with
  | nil => simp [floorSum, residue]
  | cons w ws ih =>
    have h := Nat.div_add_mod (p * w) d
    change d * (p * w / d + floorSum p d ws) + (p * w % d + residue p d ws) =
      p * (w + ws.sum)
    rw [Nat.mul_add, Nat.mul_add p]
    omega

theorem residue_bound (p d : Nat) (ws : List Nat) (hd : 0 < d) :
    residue p d ws ≤ ws.length * (d - 1) := by
  induction ws with
  | nil => simp [residue]
  | cons w ws ih =>
    have h := Nat.mod_lt (p * w) hd
    change p * w % d + residue p d ws ≤ (ws.length + 1) * (d - 1)
    rw [Nat.succ_mul]
    omega

-- Route all remaining units to the first positive weight.
def pay (p d extra : Nat) : List Nat → List Nat
  | [] => []
  | w :: ws => (p * w / d + if w = 0 then 0 else extra) ::
    pay p d (if w = 0 then extra else 0) ws

theorem pay_sum (p d : Nat) (ws : List Nat) (extra : Nat)
    (h : ws.sum > 0 ∨ extra = 0) :
    (pay p d extra ws).sum = floorSum p d ws + extra := by
  induction ws generalizing extra with
  | nil => simp_all [floorSum, pay]
  | cons w ws ih =>
    rw [pay, List.sum_cons]
    change _ = p * w / d + floorSum p d ws + extra
    by_cases hw : w = 0
    · rw [ite_eq_left hw, ite_eq_left hw, ih extra (by simp_all)]
      omega
    · rw [ite_eq_right hw, ite_eq_right hw, ih 0 (by simp)]
      omega

theorem coverage_rewards (pool : Nat) (ws : List Nat) (valid : 0 < ws.sum) :
    let extra := pool - floorSum pool ws.sum ws
    (pay pool ws.sum extra ws).sum = pool ∧ extra < ws.length := by
  have eq := division pool ws.sum ws
  rw [Nat.mul_comm pool] at eq
  have le : floorSum pool ws.sum ws ≤ pool :=
    Nat.le_of_mul_le_mul_left (by omega : ws.sum * floorSum pool ws.sum ws ≤ ws.sum * pool) valid
  have pos : 0 < ws.length := by cases ws <;> simp_all
  have bound := residue_bound pool ws.sum ws valid
  have strict := Nat.mul_lt_mul_of_pos_left (show ws.sum - 1 < ws.sum by omega) pos
  rw [Nat.mul_comm ws.length ws.sum] at strict
  dsimp
  constructor
  · rw [pay_sum _ _ _ _ (.inl valid)]
    omega
  · apply Nat.lt_of_mul_lt_mul_left (a := ws.sum)
    rw [Nat.mul_sub]
    omega

end Rewards
