use napi::bindgen_prelude::*;
use napi_derive::napi;
use wish_core::{
    allocate_item_stock, cash_charge, merged_branches, remaining_quantity, solve_dag, DagNode,
    DagPath, DagPlan, DagReq,
};

#[napi(object)]
pub struct JsRemainingQuantity {
    pub to_order: f64,
    pub to_execute: f64,
    pub used_physical: f64,
    pub used_incoming: f64,
}

#[napi(object)]
pub struct JsStockAllocationStep {
    pub owned_claimed: f64,
    pub incoming_claimed: f64,
    pub to_order: f64,
    pub awaiting_incoming: bool,
    pub fully_covered: bool,
    pub new_used: f64,
}

#[napi(object)]
pub struct JsDagPlan {
    pub chosen_path: u32,
    pub is_owned_only: bool,
    pub executable: bool,
    pub supported: bool,
    pub base_price: f64,
    pub base_effort: f64,
    pub base_hours: f64,
    pub price: f64,
    pub effort: f64,
    pub hours: f64,
    pub trip_mask: f64,
    pub height: u32,
}

impl From<DagPlan> for JsDagPlan {
    fn from(p: DagPlan) -> Self {
        JsDagPlan {
            chosen_path: p.chosen_path as u32,
            is_owned_only: p.is_owned_only,
            executable: p.executable,
            supported: p.supported,
            base_price: p.base_price as f64,
            base_effort: p.base_effort as f64 / 1_000_000.0,
            base_hours: p.base_hours as f64 / 1_000_000.0,
            price: p.price as f64,
            effort: p.effort as f64 / 1_000_000.0,
            hours: p.hours as f64 / 1_000_000.0,
            trip_mask: p.trip_mask as f64,
            height: p.height as u32,
        }
    }
}

#[inline]
fn to_u64(v: f64) -> u64 {
    if v.is_finite() && v > 0.0 {
        v as u64
    } else {
        0
    }
}

#[napi]
pub fn remaining_quantity_rs(
    required: f64,
    free_physical: f64,
    accepted_incoming: f64,
) -> JsRemainingQuantity {
    let r = remaining_quantity(
        to_u64(required),
        to_u64(free_physical),
        to_u64(accepted_incoming),
    );
    JsRemainingQuantity {
        to_order: r.to_order as f64,
        to_execute: r.to_execute as f64,
        used_physical: r.used_physical as f64,
        used_incoming: r.used_incoming as f64,
    }
}

#[napi]
pub fn cash_charge_rs(price: f64, reserved: f64) -> f64 {
    cash_charge(to_u64(price), to_u64(reserved)) as f64
}

#[napi]
pub fn merged_branches_rs(kinds: f64, batches: f64) -> f64 {
    merged_branches(to_u64(kinds), to_u64(batches)) as f64
}

#[napi]
pub fn allocate_item_stock_rs(
    stock_owned: f64,
    stock_incoming: f64,
    prior_used: f64,
    requested: f64,
) -> JsStockAllocationStep {
    let (step, new_used) = allocate_item_stock(
        to_u64(stock_owned),
        to_u64(stock_incoming),
        to_u64(prior_used),
        to_u64(requested),
    );
    JsStockAllocationStep {
        owned_claimed: step.owned_claimed as f64,
        incoming_claimed: step.incoming_claimed as f64,
        to_order: step.to_order as f64,
        awaiting_incoming: step.awaiting_incoming,
        fully_covered: step.fully_covered,
        new_used: new_used as f64,
    }
}

/// Pre-packed WishNetwork DAG held in native Rust memory for fast multi-root solving.
/// Accepts flat TypedArrays (`Float64Array` / `Uint32Array`) for minimal FFI overhead.
#[napi]
pub struct CompiledWishDag {
    nodes: Vec<DagNode>,
    paths: Vec<DagPath>,
    reqs: Vec<DagReq>,
    trip_fees: Vec<u64>,
    trip_efforts: Vec<u64>,
    trip_hours: Vec<u64>,
}

#[napi]
impl CompiledWishDag {
    /// Packing layout:
    /// - `node_u32`: [path_start, path_len, is_item] * N
    /// - `node_f64`: [stock_owned, stock_incoming, owned_unit_effort_micro] * N
    /// - `path_u32`: [req_start, req_len, flags (bit0=craft, bit1=avail, bit2=exec, bit3=supp)] * P
    /// - `path_f64`: [unit_price, unit_effort_micro, unit_hours_micro, product_count, trip_mask] * P
    /// - `req_u32`:  [child_node, once] * R
    /// - `req_f64`:  [amount] * R
    /// - `trip_f64`: [fee, effort_micro, hours_micro] * T
    #[napi(constructor)]
    pub fn new(
        node_u32: Uint32Array,
        node_f64: Float64Array,
        path_u32: Uint32Array,
        path_f64: Float64Array,
        req_u32: Uint32Array,
        req_f64: Float64Array,
        trip_f64: Float64Array,
    ) -> Self {
        let nu = node_u32.as_ref();
        let nf = node_f64.as_ref();
        let n_count = nu.len() / 3;
        let mut nodes = Vec::with_capacity(n_count);
        for i in 0..n_count {
            nodes.push(DagNode {
                path_start: nu[i * 3] as usize,
                path_len: nu[i * 3 + 1] as usize,
                is_item: nu[i * 3 + 2] != 0,
                stock_owned: to_u64(nf[i * 3]),
                stock_incoming: to_u64(nf[i * 3 + 1]),
                owned_unit_effort: to_u64(nf[i * 3 + 2]),
            });
        }

        let pu = path_u32.as_ref();
        let pf = path_f64.as_ref();
        let p_count = pu.len() / 3;
        let mut paths = Vec::with_capacity(p_count);
        for i in 0..p_count {
            let flags = pu[i * 3 + 2];
            paths.push(DagPath {
                req_start: pu[i * 3] as usize,
                req_len: pu[i * 3 + 1] as usize,
                is_craft_or_cryst: (flags & 1) != 0,
                available: (flags & 2) != 0,
                executable: (flags & 4) != 0,
                supported: (flags & 8) != 0,
                unit_price: to_u64(pf[i * 5]),
                unit_effort: to_u64(pf[i * 5 + 1]),
                unit_hours: to_u64(pf[i * 5 + 2]),
                product_count: to_u64(pf[i * 5 + 3]).max(1),
                trip_mask: to_u64(pf[i * 5 + 4]),
            });
        }

        let ru = req_u32.as_ref();
        let rf = req_f64.as_ref();
        let r_count = ru.len() / 2;
        let mut reqs = Vec::with_capacity(r_count);
        for i in 0..r_count {
            reqs.push(DagReq {
                child_node: ru[i * 2] as usize,
                once: ru[i * 2 + 1] != 0,
                amount: to_u64(rf[i]),
            });
        }

        let tf = trip_f64.as_ref();
        let t_count = tf.len() / 3;
        let mut trip_fees = Vec::with_capacity(t_count);
        let mut trip_efforts = Vec::with_capacity(t_count);
        let mut trip_hours = Vec::with_capacity(t_count);
        for i in 0..t_count {
            trip_fees.push(to_u64(tf[i * 3]));
            trip_efforts.push(to_u64(tf[i * 3 + 1]));
            trip_hours.push(to_u64(tf[i * 3 + 2]));
        }

        Self {
            nodes,
            paths,
            reqs,
            trip_fees,
            trip_efforts,
            trip_hours,
        }
    }

    #[napi]
    pub fn solve_root(&self, root_node: u32, requested: f64) -> Option<JsDagPlan> {
        solve_dag(
            &self.nodes,
            &self.paths,
            &self.reqs,
            &self.trip_fees,
            &self.trip_efforts,
            &self.trip_hours,
            root_node as usize,
            to_u64(requested),
        )
        .map(JsDagPlan::from)
    }

    /// Solves a batch of roots in one FFI call, returning flat `[price, effort_micro, chosen_path]` per root.
    #[napi]
    pub fn solve_batch(&self, roots: Uint32Array, quantities: Float64Array) -> Float64Array {
        let r_slice = roots.as_ref();
        let q_slice = quantities.as_ref();
        let count = r_slice.len().min(q_slice.len());
        let mut out = Vec::with_capacity(count * 3);
        for i in 0..count {
            match solve_dag(
                &self.nodes,
                &self.paths,
                &self.reqs,
                &self.trip_fees,
                &self.trip_efforts,
                &self.trip_hours,
                r_slice[i] as usize,
                to_u64(q_slice[i]),
            ) {
                Some(p) => {
                    out.push(p.price as f64);
                    out.push(p.effort as f64 / 1_000_000.0);
                    out.push(p.chosen_path as f64);
                }
                None => {
                    out.push(-1.0);
                    out.push(-1.0);
                    out.push(-1.0);
                }
            }
        }
        Float64Array::new(out)
    }
}
