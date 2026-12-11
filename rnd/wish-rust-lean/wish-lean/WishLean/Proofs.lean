import Aeneas
import WishLean.WishCore

open Aeneas Aeneas.Std Result wish_core

namespace WishLean.Proofs

/--
Theorem 1 (Conservation & Panic-Freedom of `remaining_quantity`):
For ALL 64-bit unsigned inputs `(required, free_physical, accepted_incoming)`:
1. Never panics/overflows.
2. `used_physical ≤ free_physical` and `used_incoming ≤ accepted_incoming`.
3. `used_physical + used_incoming + to_order = required` (exact conservation).
4. `to_execute = used_incoming + to_order` and `to_order ≤ to_execute`.
-/
@[step]
theorem remaining_quantity_spec
    (required free_physical accepted_incoming : Std.U64) :
    remaining_quantity required free_physical accepted_incoming ⦃ r =>
      r.used_physical.val ≤ free_physical.val ∧
      r.used_incoming.val ≤ accepted_incoming.val ∧
      r.used_physical.val + r.used_incoming.val + r.to_order.val = required.val ∧
      r.to_execute.val = r.used_incoming.val + r.to_order.val ∧
      r.to_order.val ≤ r.to_execute.val ⦄ := by
  unfold remaining_quantity
  split_ifs <;> step* <;> split_ifs <;> step* <;> scalar_tac

/--
Theorem 2 (Non-negativity & Exactness of `cash_charge`):
For ALL `(price, reserved)`, `cash_charge` never panics and returns `price - reserved`.
-/
@[step]
theorem cash_charge_spec (price reserved : Std.U64) :
    cash_charge price reserved ⦃ c =>
      c.val = price.val - reserved.val ∧
      c.val ≤ price.val ⦄ := by
  unfold cash_charge
  step*; scalar_tac

/--
Theorem 3 (No Double-Spending & Inventory Conservation in `allocate_item_stock`):
Provided total inventory fits in `u64` and prior claims do not exceed inventory,
`allocate_item_stock` NEVER panics/overflows, NEVER double-spends inventory,
is monotonic (`prior_used ≤ new_used`), and conserves the requested quantity.
-/
@[step]
theorem allocate_item_stock_spec
    (stock_owned stock_incoming prior_used requested : Std.U64)
    (h_fit : stock_owned.val + stock_incoming.val ≤ Std.U64.max)
    (h_prior : prior_used.val ≤ stock_owned.val + stock_incoming.val) :
    allocate_item_stock stock_owned stock_incoming prior_used requested ⦃ res =>
      let (step, new_used) := res
      prior_used.val ≤ new_used.val ∧
      new_used.val ≤ stock_owned.val + stock_incoming.val ∧
      step.owned_claimed.val + step.incoming_claimed.val + step.to_order.val = requested.val ∧
      new_used.val = prior_used.val + step.owned_claimed.val + step.incoming_claimed.val ⦄ := by
  unfold allocate_item_stock
  split_ifs <;> step* <;> split_ifs <;> step* <;> scalar_tac

/--
Theorem 4 (Alternative-Path Stock Merge Preserves Inventory Cap):
Merging `local_used` into `alt_used` across competing craft/buy paths never panics,
is monotonic (`alt_used ≤ merged`, `local_used ≤ merged`), and preserves any inventory cap `cap`.
-/
@[step]
theorem merge_used_bound_spec (alt_used local_used : Std.U64) (cap : Nat)
    (h1 : alt_used.val ≤ cap) (h2 : local_used.val ≤ cap) :
    merge_used_bound alt_used local_used ⦃ m =>
      alt_used.val ≤ m.val ∧ local_used.val ≤ m.val ∧ m.val ≤ cap ⦄ := by
  unfold merge_used_bound
  step*

/--
Theorem 5 (Craft Batch Coverage & Tightness — `ceil_batches`):
For any `amount` and `product_count ≥ 1` (with `amount < U64.max`),
`ceil_batches amount product_count` never panics and produces enough batches
to cover the full `amount`: `batches * product_count ≥ amount`, and is tight:
`(batches - 1) * product_count < amount` whenever `amount > 0`.
-/
@[step]
theorem ceil_batches_spec (amount product_count : Std.U64)
    (hpc : 1 ≤ product_count.val)
    (hfit : amount.val < Std.U64.max) :
    ceil_batches amount product_count ⦃ b =>
      amount.val ≤ b.val * product_count.val ∧
      (0 < amount.val → (b.val - 1) * product_count.val < amount.val) ⦄ := by
  unfold ceil_batches
  split_ifs with h1
  · have hpc1 : product_count.val = 1 := by scalar_tac
    step*; simp [hpc1]
  · have hdiv := Nat.div_add_mod amount.val product_count.val
    have hmod : amount.val % product_count.val < product_count.val :=
      Nat.mod_lt amount.val (by omega)
    have hq_le : amount.val / product_count.val ≤ amount.val :=
      Nat.div_le_self amount.val product_count.val
    step*
    · -- Remainder > 0 branch: `b = q + 1`
      have hb : b.val = amount.val / product_count.val + 1 := by scalar_tac
      constructor
      · rw [hb]; nlinarith
      · intro _
        rw [hb]
        have hr_pos : 0 < amount.val % product_count.val := by scalar_tac
        have : (amount.val / product_count.val + 1 - 1) * product_count.val
            = amount.val / product_count.val * product_count.val := by simp
        nlinarith
    · -- Remainder == 0 branch: `b = q`
      have hr0 : amount.val % product_count.val = 0 := by scalar_tac
      have hq_eq : q.val = amount.val / product_count.val := by scalar_tac
      constructor
      · rw [hq_eq]; nlinarith
      · intro hpos
        rw [hq_eq]
        have hq_pos : 1 ≤ amount.val / product_count.val := by
          by_contra h0
          have : amount.val / product_count.val = 0 := by omega
          nlinarith
        have hsub : (amount.val / product_count.val - 1) * product_count.val + product_count.val
            = amount.val / product_count.val * product_count.val := by
          calc (amount.val / product_count.val - 1) * product_count.val + product_count.val
              = (amount.val / product_count.val - 1 + 1) * product_count.val := by ring
            _ = amount.val / product_count.val * product_count.val := by rw [Nat.sub_add_cancel hq_pos]
        nlinarith

/--
Theorem 6a (Irreflexivity of `is_better_plan`):
No plan is strictly better than itself.
-/
@[step]
theorem is_better_plan_irrefl (p : DagPlan) :
    is_better_plan p p ⦃ b => b = false ⦄ := by
  unfold is_better_plan
  step*

/--
Theorem 6b (Asymmetry of `is_better_plan`):
If plan `a` is strictly better than `b`, then `b` is NOT strictly better than `a`.
-/
theorem is_better_plan_asymm (a b : DagPlan) :
    is_better_plan a b = ok true → is_better_plan b a = ok false := by
  intro h
  unfold is_better_plan at h ⊢
  split_ifs at h ⊢ <;> simp_all <;> scalar_tac

end WishLean.Proofs
