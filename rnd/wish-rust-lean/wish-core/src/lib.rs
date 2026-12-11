//! Pure safe Rust core extracted from L2Solo's `WishNetwork.js`.
//! Written in the Aeneas-supported Rust subset so Charon + Aeneas can
//! translate it directly to Lean 4 for formal verification.

pub const MAX_NODES: usize = 40;
pub const MAX_DEPTH: usize = 6;
pub const MAX_BRANCHES: u64 = 8;

/// Result of `WishNetwork.remainingQuantity` plus exact stock consumption breakdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemainingQuantity {
    pub to_order: u64,
    pub to_execute: u64,
    pub used_physical: u64,
    pub used_incoming: u64,
}

/// Exact integer version of `WishNetwork.remainingQuantity({ required, freePhysical, acceptedIncoming })`.
pub fn remaining_quantity(
    required: u64,
    free_physical: u64,
    accepted_incoming: u64,
) -> RemainingQuantity {
    let used_physical = if required < free_physical {
        required
    } else {
        free_physical
    };
    let to_execute = required - used_physical;
    let used_incoming = if to_execute < accepted_incoming {
        to_execute
    } else {
        accepted_incoming
    };
    let to_order = to_execute - used_incoming;
    RemainingQuantity {
        to_order,
        to_execute,
        used_physical,
        used_incoming,
    }
}

/// Exact integer version of `WishNetwork.cashCharge(price, reserved)`.
pub fn cash_charge(price: u64, reserved: u64) -> u64 {
    if price > reserved {
        price - reserved
    } else {
        0
    }
}

/// Exact integer version of `WishNetwork.mergedBranches(kinds, batches)`.
/// Computes C(kinds + batches - 1, batches), capped as soon as it exceeds `MAX_BRANCHES`.
pub fn merged_branches(kinds: u64, batches: u64) -> u64 {
    if kinds <= 1 || batches == 0 {
        return 1;
    }
    let mut total: u64 = 1;
    let mut at: u64 = 1;
    while at <= batches && total <= MAX_BRANCHES {
        let factor = match (kinds - 1).checked_add(at) {
            Some(v) => v,
            None => return MAX_BRANCHES + 1,
        };
        let prod = match total.checked_mul(factor) {
            Some(v) => v,
            None => return MAX_BRANCHES + 1,
        };
        total = prod / at;
        at += 1;
    }
    total
}

/// Result of allocating stock for a single item node during `WishNetwork.solve`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StockAllocationStep {
    pub owned_claimed: u64,
    pub incoming_claimed: u64,
    pub to_order: u64,
    pub awaiting_incoming: bool,
    pub fully_covered: bool,
}

/// Exact equivalent of `WishNetwork.js:356-374`:
/// subtracts prior claims from `(stock_owned, stock_incoming)` and returns `(step, new_used)`.
pub fn allocate_item_stock(
    stock_owned: u64,
    stock_incoming: u64,
    prior_used: u64,
    requested: u64,
) -> (StockAllocationStep, u64) {
    let free_physical = if stock_owned > prior_used {
        stock_owned - prior_used
    } else {
        0
    };
    let used_from_incoming = if prior_used > stock_owned {
        prior_used - stock_owned
    } else {
        0
    };
    let free_incoming = if stock_incoming > used_from_incoming {
        stock_incoming - used_from_incoming
    } else {
        0
    };
    let rem = remaining_quantity(requested, free_physical, free_incoming);
    let claimed = rem.used_physical + rem.used_incoming;
    let new_used = prior_used + claimed;
    let step = StockAllocationStep {
        owned_claimed: rem.used_physical,
        incoming_claimed: rem.used_incoming,
        to_order: rem.to_order,
        awaiting_incoming: rem.used_incoming > 0,
        fully_covered: rem.to_order == 0,
    };
    (step, new_used)
}

/// Merges a child branch's stock claim into the alternative-path upper bound (`WishNetwork.js:488`):
/// `alternativeUse[i] = max(alternativeUse[i], localUsed[i])`.
/// Preserves the stock bound `alternativeUse[i] <= stock_total[i]`!
pub fn merge_used_bound(alt_used: u64, local_used: u64) -> u64 {
    if local_used > alt_used {
        local_used
    } else {
        alt_used
    }
}

/// Flat-array requirement edge in the WishNetwork DAG.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DagReq {
    pub child_node: usize,
    pub amount: u64,
    pub once: bool,
}

/// Flat-array path descriptor for a node in the WishNetwork DAG.
/// Effort and hours are fixed-point micro-hours (1_000_000 = 1.0 hour).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DagPath {
    pub req_start: usize,
    pub req_len: usize,
    pub unit_price: u64,
    pub unit_effort: u64,
    pub unit_hours: u64,
    pub product_count: u64,
    pub is_craft_or_cryst: bool,
    pub available: bool,
    pub executable: bool,
    pub supported: bool,
    pub trip_mask: u64,
}

/// Flat-array node descriptor in the WishNetwork DAG.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DagNode {
    pub path_start: usize,
    pub path_len: usize,
    pub is_item: bool,
    pub stock_owned: u64,
    pub stock_incoming: u64,
    /// Fixed-point micro-hours opportunity value per owned unit (`exitValue * adenaToHours`).
    pub owned_unit_effort: u64,
}

/// Solved plan for a node in the WishNetwork DAG.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DagPlan {
    pub chosen_path: usize,
    pub is_owned_only: bool,
    pub executable: bool,
    pub supported: bool,
    pub base_price: u64,
    pub base_effort: u64,
    pub base_hours: u64,
    pub price: u64,
    pub effort: u64,
    pub hours: u64,
    pub trip_mask: u64,
    pub height: u64,
}

/// Comparator matching `WishNetwork.js:547` (ordinary mode):
/// executable desc, supported desc, effort asc, price asc.
/// Returns true if `cand` is strictly better than `best`.
pub fn is_better_plan(cand: &DagPlan, best: &DagPlan) -> bool {
    if cand.executable != best.executable {
        return cand.executable;
    }
    if cand.supported != best.supported {
        return cand.supported;
    }
    if cand.effort != best.effort {
        return cand.effort < best.effort;
    }
    cand.price < best.price
}

/// Computes ceil(amount / product_count) safely for craft/crystallize batches.
pub fn ceil_batches(amount: u64, product_count: u64) -> u64 {
    if product_count <= 1 {
        return amount;
    }
    let q = amount / product_count;
    let r = amount % product_count;
    if r > 0 {
        q + 1
    } else {
        q
    }
}

/// Sums trip fees, effort, and hours for all bits set in `trip_mask`.
pub fn sum_trips(
    trip_mask: u64,
    trip_fees: &[u64],
    trip_efforts: &[u64],
    trip_hours: &[u64],
) -> (u64, u64, u64) {
    let mut fees: u64 = 0;
    let mut effort: u64 = 0;
    let mut hours: u64 = 0;
    let len = trip_fees.len();
    let mut i: usize = 0;
    while i < len && i < 64 {
        let bit = 1u64 << (i as u32);
        if (trip_mask & bit) != 0 {
            fees = fees.saturating_add(trip_fees[i]);
            effort = effort.saturating_add(trip_efforts[i]);
            hours = hours.saturating_add(trip_hours[i]);
        }
        i += 1;
    }
    (fees, effort, hours)
}

/// Element-wise max of two `[u64; MAX_NODES]` stock claim arrays (`WishNetwork.js:488`).
pub fn merge_used_arrays(alt_used: &mut [u64; MAX_NODES], local_used: &[u64; MAX_NODES]) {
    let mut k: usize = 0;
    while k < MAX_NODES {
        alt_used[k] = merge_used_bound(alt_used[k], local_used[k]);
        k += 1;
    }
}

/// Evaluates requirements `[r_off .. path.req_len)` recursively (LLVM compiles to a flat loop;
/// pure mutual recursion lets Lean 4 / Aeneas prove monotonicity automatically).
fn eval_path_reqs(
    nodes: &[DagNode],
    paths: &[DagPath],
    reqs: &[DagReq],
    trip_fees: &[u64],
    trip_efforts: &[u64],
    trip_hours: &[u64],
    path: DagPath,
    p_off: usize,
    units: u64,
    remaining_depth: usize,
    next_visiting: u64,
    r_off: usize,
    price: u64,
    effort: u64,
    hours: u64,
    executable: bool,
    supported: bool,
    trip_mask: u64,
    height: u64,
    local_used: &mut [u64; MAX_NODES],
) -> Option<DagPlan> {
    if r_off >= path.req_len {
        let (t_fees, t_effort, t_hours) =
            sum_trips(trip_mask, trip_fees, trip_efforts, trip_hours);
        return Some(DagPlan {
            chosen_path: p_off,
            is_owned_only: false,
            executable,
            supported,
            base_price: price,
            base_effort: effort,
            base_hours: hours,
            price: price.saturating_add(t_fees),
            effort: effort.saturating_add(t_effort),
            hours: hours.saturating_add(t_hours),
            trip_mask,
            height,
        });
    }
    if remaining_depth == 0 {
        return None;
    }
    let r_idx = path.req_start + r_off;
    if r_idx >= reqs.len() {
        return None;
    }
    let req = reqs[r_idx];
    let child_req = if req.once {
        req.amount
    } else {
        req.amount.saturating_mul(units)
    };
    if child_req == 0 {
        return None;
    }
    let child = solve_dag_rec(
        nodes,
        paths,
        reqs,
        trip_fees,
        trip_efforts,
        trip_hours,
        req.child_node,
        child_req,
        remaining_depth - 1,
        next_visiting,
        local_used,
    )?;
    let next_exec = executable && child.executable;
    let next_supp = supported && child.supported;
    let next_price = price.saturating_add(child.base_price);
    let next_effort = effort.saturating_add(child.base_effort);
    let next_hours = hours.saturating_add(child.base_hours);
    let next_trips = trip_mask | child.trip_mask;
    let child_h = child.height.saturating_add(1);
    let next_height = if child_h > height { child_h } else { height };
    eval_path_reqs(
        nodes,
        paths,
        reqs,
        trip_fees,
        trip_efforts,
        trip_hours,
        path,
        p_off,
        units,
        remaining_depth,
        next_visiting,
        r_off + 1,
        next_price,
        next_effort,
        next_hours,
        next_exec,
        next_supp,
        next_trips,
        next_height,
        local_used,
    )
}

/// Evaluates a single candidate path for a node, mutating `local_used` for child stock claims.
fn eval_path(
    nodes: &[DagNode],
    paths: &[DagPath],
    reqs: &[DagReq],
    trip_fees: &[u64],
    trip_efforts: &[u64],
    trip_hours: &[u64],
    path: DagPath,
    p_off: usize,
    amount: u64,
    own_effort: u64,
    remaining_depth: usize,
    next_visiting: u64,
    local_used: &mut [u64; MAX_NODES],
) -> Option<DagPlan> {
    if !path.available {
        return None;
    }
    let units = if path.is_craft_or_cryst {
        ceil_batches(amount, path.product_count)
    } else {
        amount
    };
    if units == 0 {
        return None;
    }
    let price = path.unit_price.saturating_mul(units);
    let effort = path
        .unit_effort
        .saturating_mul(units)
        .saturating_add(own_effort);
    let hours = path.unit_hours.saturating_mul(units);
    eval_path_reqs(
        nodes,
        paths,
        reqs,
        trip_fees,
        trip_efforts,
        trip_hours,
        path,
        p_off,
        units,
        remaining_depth,
        next_visiting,
        0,
        price,
        effort,
        hours,
        path.executable,
        path.supported,
        path.trip_mask,
        0,
        local_used,
    )
}

/// Evaluates candidate paths `[p_off .. node.path_len)` recursively.
fn solve_dag_paths(
    nodes: &[DagNode],
    paths: &[DagPath],
    reqs: &[DagReq],
    trip_fees: &[u64],
    trip_efforts: &[u64],
    trip_hours: &[u64],
    path_start: usize,
    path_len: usize,
    p_off: usize,
    amount: u64,
    own_effort: u64,
    remaining_depth: usize,
    next_visiting: u64,
    base_used: &[u64; MAX_NODES],
    alt_used: &mut [u64; MAX_NODES],
    has_best: bool,
    best: DagPlan,
) -> Option<DagPlan> {
    if p_off >= path_len {
        return if has_best { Some(best) } else { None };
    }
    let p_idx = path_start + p_off;
    let mut next_has_best = has_best;
    let mut next_best = best;
    if p_idx < paths.len() {
        let mut local_used: [u64; MAX_NODES] = *base_used;
        if let Some(cand) = eval_path(
            nodes,
            paths,
            reqs,
            trip_fees,
            trip_efforts,
            trip_hours,
            paths[p_idx],
            p_off,
            amount,
            own_effort,
            remaining_depth,
            next_visiting,
            &mut local_used,
        ) {
            merge_used_arrays(alt_used, &local_used);
            if !next_has_best || is_better_plan(&cand, &next_best) {
                next_best = cand;
                next_has_best = true;
            }
        }
    }
    solve_dag_paths(
        nodes,
        paths,
        reqs,
        trip_fees,
        trip_efforts,
        trip_hours,
        path_start,
        path_len,
        p_off + 1,
        amount,
        own_effort,
        remaining_depth,
        next_visiting,
        base_used,
        alt_used,
        next_has_best,
        next_best,
    )
}

/// Zero-allocation recursive DAG solver for `WishNetwork.solve` (allocation mode).
/// - `visiting`: 64-bit bitmask of currently active recursion nodes (O(1) cycle check).
/// - `used`: stack-allocated `[u64; MAX_NODES]` stock claim array (zero heap allocs!).
/// - `remaining_depth`: decreases by 1 per level, guaranteeing termination in `<= MAX_DEPTH + 1`.
pub fn solve_dag_rec(
    nodes: &[DagNode],
    paths: &[DagPath],
    reqs: &[DagReq],
    trip_fees: &[u64],
    trip_efforts: &[u64],
    trip_hours: &[u64],
    node_idx: usize,
    requested: u64,
    remaining_depth: usize,
    visiting: u64,
    used: &mut [u64; MAX_NODES],
) -> Option<DagPlan> {
    if node_idx >= nodes.len() || node_idx >= MAX_NODES {
        return None;
    }
    let node_bit = 1u64 << (node_idx as u32);
    if (visiting & node_bit) != 0 {
        return None;
    }
    let node = nodes[node_idx];
    let mut amount = requested;
    let mut own_effort: u64 = 0;

    if node.is_item {
        let prior = used[node_idx];
        let (step, new_used) =
            allocate_item_stock(node.stock_owned, node.stock_incoming, prior, requested);
        own_effort = step.owned_claimed.saturating_mul(node.owned_unit_effort);
        let incoming_held = step.awaiting_incoming;
        amount = step.to_order;
        if step.owned_claimed > 0 || step.incoming_claimed > 0 {
            used[node_idx] = new_used;
        }
        if step.fully_covered {
            return Some(DagPlan {
                chosen_path: 0,
                is_owned_only: true,
                executable: !incoming_held,
                supported: true,
                base_price: 0,
                base_effort: own_effort,
                base_hours: 0,
                price: 0,
                effort: own_effort,
                hours: 0,
                trip_mask: 0,
                height: 0,
            });
        }
    }

    let next_visiting = visiting | node_bit;
    let base_used: [u64; MAX_NODES] = *used;
    let mut alt_used: [u64; MAX_NODES] = *used;
    let empty_best = DagPlan {
        chosen_path: 0,
        is_owned_only: false,
        executable: false,
        supported: false,
        base_price: 0,
        base_effort: 0,
        base_hours: 0,
        price: 0,
        effort: 0,
        hours: 0,
        trip_mask: 0,
        height: 0,
    };

    let result = solve_dag_paths(
        nodes,
        paths,
        reqs,
        trip_fees,
        trip_efforts,
        trip_hours,
        node.path_start,
        node.path_len,
        0,
        amount,
        own_effort,
        remaining_depth,
        next_visiting,
        &base_used,
        &mut alt_used,
        false,
        empty_best,
    );

    if result.is_some() {
        *used = alt_used;
    }
    result
}

/// Top-level entry point for solving a root node with a fresh zeroed `[u64; MAX_NODES]` stack array.
pub fn solve_dag(
    nodes: &[DagNode],
    paths: &[DagPath],
    reqs: &[DagReq],
    trip_fees: &[u64],
    trip_efforts: &[u64],
    trip_hours: &[u64],
    root_node: usize,
    requested: u64,
) -> Option<DagPlan> {
    let mut used = [0u64; MAX_NODES];
    solve_dag_rec(
        nodes,
        paths,
        reqs,
        trip_fees,
        trip_efforts,
        trip_hours,
        root_node,
        requested,
        MAX_DEPTH,
        0,
        &mut used,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_remaining_quantity_conservation() {
        for req in 0..=10 {
            for phys in 0..=10 {
                for inc in 0..=10 {
                    let r = remaining_quantity(req, phys, inc);
                    assert!(r.used_physical <= phys);
                    assert!(r.used_incoming <= inc);
                    assert_eq!(r.used_physical + r.used_incoming + r.to_order, req);
                    assert_eq!(r.to_execute, r.used_incoming + r.to_order);
                }
            }
        }
    }

    #[test]
    fn test_solve_dag_craft_vs_buy() {
        // Node 0: B-grade sword (can buy for 1000 adena, OR craft from 2x Node 1 + 1x Node 2)
        // Node 1: Crystal (buy for 200 adena, have 1 owned!)
        // Node 2: Recipe (buy for 100 adena, once=true)
        let nodes = [
            DagNode { path_start: 0, path_len: 2, is_item: true, stock_owned: 0, stock_incoming: 0, owned_unit_effort: 0 },
            DagNode { path_start: 2, path_len: 1, is_item: true, stock_owned: 1, stock_incoming: 0, owned_unit_effort: 0 },
            DagNode { path_start: 3, path_len: 1, is_item: true, stock_owned: 0, stock_incoming: 0, owned_unit_effort: 0 },
        ];
        let paths = [
            // Path 0 of Node 0: buy directly for 1000
            DagPath { req_start: 0, req_len: 0, unit_price: 1000, unit_effort: 1_000_000, unit_hours: 100_000, product_count: 1, is_craft_or_cryst: false, available: true, executable: true, supported: true, trip_mask: 1 },
            // Path 1 of Node 0: craft from 2x Node 1 + 1x Node 2 (craft fee 50)
            DagPath { req_start: 0, req_len: 2, unit_price: 50, unit_effort: 50_000, unit_hours: 50_000, product_count: 1, is_craft_or_cryst: true, available: true, executable: true, supported: true, trip_mask: 1 },
            // Path 0 of Node 1: buy crystal for 200
            DagPath { req_start: 0, req_len: 0, unit_price: 200, unit_effort: 200_000, unit_hours: 10_000, product_count: 1, is_craft_or_cryst: false, available: true, executable: true, supported: true, trip_mask: 2 },
            // Path 0 of Node 2: buy recipe for 100
            DagPath { req_start: 0, req_len: 0, unit_price: 100, unit_effort: 100_000, unit_hours: 10_000, product_count: 1, is_craft_or_cryst: false, available: true, executable: true, supported: true, trip_mask: 2 },
        ];
        let reqs = [
            DagReq { child_node: 1, amount: 2, once: false },
            DagReq { child_node: 2, amount: 1, once: true },
        ];
        let trip_fees = [10, 20];
        let trip_efforts = [10_000, 20_000];
        let trip_hours = [10_000, 20_000];

        let plan = solve_dag(&nodes, &paths, &reqs, &trip_fees, &trip_efforts, &trip_hours, 0, 1).unwrap();
        // Craft wins: 50 + (2-1)*200 + 100 = 350 base + 30 trip fees = 380!
        assert_eq!(plan.chosen_path, 1);
        assert_eq!(plan.base_price, 350);
        assert_eq!(plan.price, 380);
        assert_eq!(plan.trip_mask, 3);
    }
}
