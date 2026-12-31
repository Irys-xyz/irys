import Std

namespace Difficulty

def space : Nat := 2^256

-- Wrapping negation on one 256-bit word.
def neg (word : Nat) : Nat := if word = 0 then 0 else space - word

def scaled (d factor : Nat) : Nat :=
  let product := neg d * factor
  if product < space then neg product else 0

theorem inclusive (d factor : Nat) (hd : d ≤ space - 1) (hf : 0 < factor) :
    let threshold := scaled d factor
    threshold ≤ space - 1 ∧
      space - 1 - threshold + 1 = min space ((space - 1 - d + 1) * factor) := by
  have hs : 0 < space := by decide
  have h : space - 1 - d + 1 = space - d := by omega
  dsimp only
  rw [h]
  by_cases zero : d = 0
  · subst d
    have high : space ≤ space * factor := Nat.le_mul_of_pos_right space hf
    simp only [scaled, neg, ↓reduceIte, Nat.zero_mul, hs, Nat.sub_zero]
    omega
  · have hp := Nat.mul_pos (show 0 < space - d by omega) hf
    simp only [scaled, neg, zero, ↓reduceIte]
    rw [ite_eq_right (Nat.ne_of_gt hp)]
    split <;> omega

end Difficulty
