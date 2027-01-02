//! Dual-mode geodata backend abstraction supporting legacy `.l2j`, runtime `.l2g2`,
//! and bounded A/B shadow comparison (`l2j` authoritative + `l2g2` telemetry).
//!
//! All coordinates crossing [`GeodataBackend`] and [`L2g2Backend`] APIs are strictly in
//! server standing space (`server_z = raw_z + SERVER_Z_OFFSET`). Conversion to/from
//! raw UE2 space happens strictly inside `L2g2Region::*_server` calls.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use l2g2_core::{
    DismountOutcome, L2g2Region, MIN_RELOCATE_COMPONENT_POLYS, REGION_WORLD_SIZE, SurfaceTag,
};

use crate::{
    DynamicBarriers, FindPathOutcome, FindPathOptions, GeodataWorld, LosOutcome,
    WalkStraightOutcome, los_near_2d_clear, los_same_cell_clear, region_x_of, region_y_of,
};

/// Default calibrated eye height offset (raw UE2 units) for `STATIC_LOS_BVH` rays
/// (inside the calibrated `40u..=50u` chest/eye band; matches `l2-geo-viewer`).
pub const L2G2_LOS_EYE_OFFSET: f32 = 48.0;
/// Default standing vertical clearance (raw UE2 units) for walk/path/dismount queries.
pub const L2G2_MIN_WALK_CLEARANCE: f32 = 46.0;
/// Default upward probe offset (UE2 units) when snapping `floor_z` downward.
/// Kept at `32.0` to match `walk_straight_end` and avoid latching onto low
/// doorway lintels/ceilings (`~48u..62u`).
pub const L2G2_FLOOR_PROBE_UP: f32 = 32.0;
/// Default horizontal search radius (UE2 units) when relocating unsafe wyvern dismounts.
pub const L2G2_DISMOUNT_SEARCH_RADIUS: f32 = 640.0;
/// Maximum number of mismatch samples retained in [`AbShadowStats`].
pub const SHADOW_SAMPLE_CAP: usize = 32;
/// Maximum crossed regions traced in a single segment query (loop guard).
const MAX_CROSSED_REGIONS: usize = 16;

/// Selected runtime geodata backend mode (`L2NODE_GEODATA_FORMAT=l2j|l2g2|ab-shadow`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum GeodataFormat {
    #[default]
    L2j,
    L2g2,
    AbShadow,
}

impl GeodataFormat {
    /// Parses a format string (`"l2j"`, `"l2g2"`, `"ab-shadow"`, `"ab_shadow"`).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "l2j" => Some(Self::L2j),
            "l2g2" => Some(Self::L2g2),
            "ab-shadow" | "ab_shadow" => Some(Self::AbShadow),
            _ => None,
        }
    }

    /// Reads `L2NODE_GEODATA_FORMAT` from the environment, returning `(format, warning)`
    /// if a non-empty unrecognized value fell back to [`Self::L2j`].
    pub fn from_env_checked() -> (Self, Option<String>) {
        let Ok(raw) = std::env::var("L2NODE_GEODATA_FORMAT") else {
            return (Self::L2j, None);
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return (Self::L2j, None);
        }
        match Self::parse(trimmed) {
            Some(fmt) => (fmt, None),
            None => (
                Self::L2j,
                Some(format!(
                    "geodata: unknown L2NODE_GEODATA_FORMAT={trimmed:?}; falling back to l2j"
                )),
            ),
        }
    }

    /// Reads `L2NODE_GEODATA_FORMAT` from the environment, defaulting to [`Self::L2j`].
    pub fn from_env() -> Self {
        Self::from_env_checked().0
    }

    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::L2j => "l2j",
            Self::L2g2 => "l2g2",
            Self::AbShadow => "ab-shadow",
        }
    }
}

/// Operation class tracked by [`AbShadowStats`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShadowOp {
    FloorZ,
    WalkStraight,
    LineOfSight,
    CeilingWithin,
}

impl ShadowOp {
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FloorZ => "floor_z",
            Self::WalkStraight => "walk_straight",
            Self::LineOfSight => "has_line_of_sight",
            Self::CeilingWithin => "has_ceiling_within",
        }
    }
}

/// One bounded sample of an `l2j` vs `l2g2` shadow comparison mismatch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShadowMismatchSample {
    pub op: ShadowOp,
    pub from: (i32, i32, i32),
    pub to: Option<(i32, i32, i32)>,
    pub l2j: String,
    pub l2g2: String,
}

/// Bounded mismatch counters and sample ring buffer for `ab-shadow` mode.
#[derive(Clone, Debug, Default)]
pub struct AbShadowStats {
    pub total_checks: u64,
    pub floor_z_mismatches: u64,
    pub walk_straight_mismatches: u64,
    pub los_mismatches: u64,
    pub ceiling_mismatches: u64,
    pub samples: VecDeque<ShadowMismatchSample>,
}

impl AbShadowStats {
    #[inline]
    pub fn record_check(&mut self) {
        self.total_checks = self.total_checks.saturating_add(1);
    }

    pub fn record_mismatch(&mut self, sample: ShadowMismatchSample) {
        match sample.op {
            ShadowOp::FloorZ => {
                self.floor_z_mismatches = self.floor_z_mismatches.saturating_add(1);
            }
            ShadowOp::WalkStraight => {
                self.walk_straight_mismatches = self.walk_straight_mismatches.saturating_add(1);
            }
            ShadowOp::LineOfSight => {
                self.los_mismatches = self.los_mismatches.saturating_add(1);
            }
            ShadowOp::CeilingWithin => {
                self.ceiling_mismatches = self.ceiling_mismatches.saturating_add(1);
            }
        }
        if self.samples.len() >= SHADOW_SAMPLE_CAP {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
    }

    #[inline]
    pub fn total_mismatches(&self) -> u64 {
        self.floor_z_mismatches
            .saturating_add(self.walk_straight_mismatches)
            .saturating_add(self.los_mismatches)
            .saturating_add(self.ceiling_mismatches)
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Unified server-frame geodata query interface implemented by legacy `.l2j`
/// and runtime `.l2g2` backends.
pub trait GeodataBackend {
    fn format(&self) -> GeodataFormat;
    fn has_region_for(&mut self, x: i32, y: i32) -> bool;
    fn floor_z(&mut self, x: i32, y: i32, z: i32) -> Option<i32>;
    fn has_ceiling_within(&mut self, x: i32, y: i32, z: i32, clearance: i32) -> Option<bool>;
    fn stand_point_walkable(&mut self, x: i32, y: i32, z: i32, max_z_diff: u32) -> Option<bool>;
    fn has_line_of_sight(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        barriers: DynamicBarriers<'_>,
    ) -> bool;
    fn walk_straight_end(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        barriers: DynamicBarriers<'_>,
    ) -> (bool, (i32, i32, i32));
    fn safe_dismount_landing(
        &mut self,
        x: i32,
        y: i32,
        z: i32,
        min_clearance: f32,
        search_radius: f32,
    ) -> DismountOutcome;
    fn find_path(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        max_nodes: u32,
        goal_radius: f64,
        goal_z_tolerance: f64,
        barriers: DynamicBarriers<'_>,
    ) -> Option<Vec<(i32, i32, i32)>>;
}

/// Thin [`GeodataBackend`] adapter wrapping the existing [`GeodataWorld`] (`.l2j`).
pub struct LegacyL2jBackend<'a> {
    world: &'a mut GeodataWorld,
}

impl<'a> LegacyL2jBackend<'a> {
    #[inline]
    pub fn new(world: &'a mut GeodataWorld) -> Self {
        Self { world }
    }
}

impl GeodataBackend for LegacyL2jBackend<'_> {
    #[inline]
    fn format(&self) -> GeodataFormat {
        GeodataFormat::L2j
    }

    #[inline]
    fn has_region_for(&mut self, x: i32, y: i32) -> bool {
        self.world.has_loaded_region(x, y)
    }

    #[inline]
    fn floor_z(&mut self, x: i32, y: i32, z: i32) -> Option<i32> {
        self.world.floor_z(x, y, z)
    }

    #[inline]
    fn has_ceiling_within(&mut self, x: i32, y: i32, z: i32, clearance: i32) -> Option<bool> {
        self.world.has_ceiling_within(x, y, z, clearance)
    }

    #[inline]
    fn stand_point_walkable(&mut self, x: i32, y: i32, z: i32, max_z_diff: u32) -> Option<bool> {
        self.world.stand_point_walkable(x, y, z, max_z_diff)
    }

    fn has_line_of_sight(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        barriers: DynamicBarriers<'_>,
    ) -> bool {
        match self.world.has_line_of_sight(
            f64::from(from.0),
            f64::from(from.1),
            f64::from(from.2),
            f64::from(to.0),
            f64::from(to.1),
            f64::from(to.2),
            barriers,
        ) {
            LosOutcome::Result(ok) => ok,
            LosOutcome::NeedRegion(_, _) => !self.world.fail_closed_missing_regions(),
        }
    }

    fn walk_straight_end(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        barriers: DynamicBarriers<'_>,
    ) -> (bool, (i32, i32, i32)) {
        match self.world.walk_straight(
            f64::from(from.0),
            f64::from(from.1),
            f64::from(from.2),
            f64::from(to.0),
            f64::from(to.1),
            f64::from(to.2),
            barriers,
        ) {
            WalkStraightOutcome::Result {
                reached,
                stop_cx,
                stop_cy,
                stop_cz,
            } => {
                if reached {
                    (true, to)
                } else {
                    (
                        false,
                        (
                            stop_cx.saturating_mul(16).saturating_add(8),
                            stop_cy.saturating_mul(16).saturating_add(8),
                            stop_cz.round() as i32,
                        ),
                    )
                }
            }
            WalkStraightOutcome::NeedRegion(_, _) => {
                let clear = !self.world.fail_closed_missing_regions();
                (clear, if clear { to } else { from })
            }
        }
    }

    fn safe_dismount_landing(
        &mut self,
        x: i32,
        y: i32,
        z: i32,
        _min_clearance: f32,
        _search_radius: f32,
    ) -> DismountOutcome {
        if self.world.is_in_virtual_obstacle(x, y) {
            return DismountOutcome::Deny;
        }
        if !self.world.has_loaded_region(x, y) {
            return if self.world.fail_closed_missing_regions() {
                DismountOutcome::Deny
            } else {
                DismountOutcome::Allow {
                    z: z as f32,
                    tag: SurfaceTag::Walkable,
                }
            };
        }
        // Legacy `.l2j` has no surface classification tag; preserve flying dismount over open ground
        // by accepting wide vertical Z delta while still rejecting closed (`nswe == 0`) cells.
        if self.world.stand_point_walkable(x, y, z, u32::MAX) == Some(true) {
            let fz = self.world.floor_z(x, y, z).unwrap_or(z);
            DismountOutcome::Allow {
                z: fz as f32,
                tag: SurfaceTag::Walkable,
            }
        } else {
            DismountOutcome::Deny
        }
    }

    fn find_path(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        max_nodes: u32,
        goal_radius: f64,
        goal_z_tolerance: f64,
        barriers: DynamicBarriers<'_>,
    ) -> Option<Vec<(i32, i32, i32)>> {
        let opts = FindPathOptions {
            max_nodes,
            goal_radius,
            goal_z_tolerance,
            heuristic_weight: 1.25,
            preserve_turns: false,
        };
        match self.world.find_path(
            f64::from(from.0),
            f64::from(from.1),
            f64::from(from.2),
            f64::from(to.0),
            f64::from(to.1),
            f64::from(to.2),
            opts,
            barriers,
        ) {
            FindPathOutcome::Found { points, .. } => Some(
                points
                    .into_iter()
                    .map(|(px, py, pz)| (px.round() as i32, py.round() as i32, pz.round() as i32))
                    .collect(),
            ),
            FindPathOutcome::NeedRegion(_, _) | FindPathOutcome::NotFound { .. } => None,
        }
    }
}

/// Splits a 2D segment `(from_x, from_y) -> (to_x, to_y)` across `32_768u` region
/// boundaries, returning ordered `(rx, ry, t0, t1)` intervals in `[0.0, 1.0]`.
pub fn collect_crossed_regions(
    from_x: f64,
    from_y: f64,
    to_x: f64,
    to_y: f64,
) -> Vec<(i32, i32, f64, f64)> {
    let srx = region_x_of(from_x.floor() as i32);
    let sry = region_y_of(from_y.floor() as i32);
    let erx = region_x_of(to_x.floor() as i32);
    let ery = region_y_of(to_y.floor() as i32);
    if srx == erx && sry == ery {
        return vec![(srx, sry, 0.0, 1.0)];
    }

    let mut ts = Vec::with_capacity(MAX_CROSSED_REGIONS + 1);
    ts.push(0.0f64);
    ts.push(1.0f64);

    let dx = to_x - from_x;
    if dx.abs() > 1e-9 {
        let (rx0, rx1) = (srx.min(erx), srx.max(erx));
        let steps = (rx1 - rx0).min(MAX_CROSSED_REGIONS as i32);
        for k in 1..=steps {
            let rx_bound = if erx >= srx { rx0 + k } else { rx1 - k + 1 };
            let wx = f64::from((rx_bound - crate::REGION_OFFSET_X) * REGION_WORLD_SIZE);
            let t = (wx - from_x) / dx;
            if t > 0.0 && t < 1.0 {
                ts.push(t);
            }
        }
    }

    let dy = to_y - from_y;
    if dy.abs() > 1e-9 {
        let (ry0, ry1) = (sry.min(ery), sry.max(ery));
        let steps = (ry1 - ry0).min(MAX_CROSSED_REGIONS as i32);
        for k in 1..=steps {
            let ry_bound = if ery >= sry { ry0 + k } else { ry1 - k + 1 };
            let wy = f64::from((ry_bound - crate::REGION_OFFSET_Y) * REGION_WORLD_SIZE);
            let t = (wy - from_y) / dy;
            if t > 0.0 && t < 1.0 {
                ts.push(t);
            }
        }
    }

    ts.sort_by(|a, b| a.total_cmp(b));
    ts.dedup_by(|a, b| (*a - *b).abs() <= 1e-9);

    let mut out: Vec<(i32, i32, f64, f64)> =
        Vec::with_capacity(ts.len().saturating_sub(1).min(MAX_CROSSED_REGIONS));
    for w in ts.windows(2) {
        let (t0, t1) = (w[0], w[1]);
        if t1 <= t0 {
            continue;
        }
        let tm = (t0 + t1) * 0.5;
        let mx = from_x + dx * tm;
        let my = from_y + dy * tm;
        let rx = region_x_of(mx.floor() as i32);
        let ry = region_y_of(my.floor() as i32);
        if let Some(last) = out.last_mut()
            && last.0 == rx
            && last.1 == ry
        {
            last.3 = t1;
        } else if out.len() < MAX_CROSSED_REGIONS {
            out.push((rx, ry, t0, t1));
        } else {
            break;
        }
    }
    if out.is_empty() {
        out.push((srx, sry, 0.0, 1.0));
    }
    out
}

/// Runtime `.l2g2` region store and server-frame query engine.
///
/// Dynamic barriers (`siege_blocks`, `clan_hall_blocks`, `garden_blocks`, and
/// virtual obstacles) live on the accompanying [`GeodataWorld`] and are always
/// evaluated strictly BEFORE any static `L2g2Region` BVH or NavMesh query.
#[derive(Debug)]
pub struct L2g2Backend {
    regions: HashMap<(i32, i32), Option<Arc<L2g2Region>>>,
    fail_closed_missing_regions: bool,
    los_eye_offset: f32,
    min_walk_clearance: f32,
}

impl Default for L2g2Backend {
    fn default() -> Self {
        Self::new()
    }
}

impl L2g2Backend {
    pub fn new() -> Self {
        Self {
            regions: HashMap::new(),
            fail_closed_missing_regions: false,
            los_eye_offset: L2G2_LOS_EYE_OFFSET,
            min_walk_clearance: L2G2_MIN_WALK_CLEARANCE,
        }
    }

    #[inline]
    pub fn set_fail_closed_missing_regions(&mut self, fail_closed: bool) {
        self.fail_closed_missing_regions = fail_closed;
    }

    #[inline]
    pub fn fail_closed_missing_regions(&self) -> bool {
        self.fail_closed_missing_regions
    }

    #[inline]
    pub fn set_los_eye_offset(&mut self, offset: f32) {
        self.los_eye_offset = offset.max(0.0);
    }

    #[inline]
    pub fn los_eye_offset(&self) -> f32 {
        self.los_eye_offset
    }

    #[inline]
    pub fn set_min_walk_clearance(&mut self, clearance: f32) {
        self.min_walk_clearance = clearance.max(0.0);
    }

    #[inline]
    pub fn min_walk_clearance(&self) -> f32 {
        self.min_walk_clearance
    }

    pub fn register_shared_region(&mut self, rx: i32, ry: i32, region: Arc<L2g2Region>) {
        self.regions.insert((rx, ry), Some(region));
    }

    pub fn register_missing_region(&mut self, rx: i32, ry: i32) {
        self.regions.insert((rx, ry), None);
    }

    #[inline]
    pub fn get_region(&self, rx: i32, ry: i32) -> Option<&Arc<L2g2Region>> {
        self.regions.get(&(rx, ry)).and_then(Option::as_ref)
    }

    #[inline]
    pub fn has_region_entry(&self, rx: i32, ry: i32) -> bool {
        self.regions.contains_key(&(rx, ry))
    }

    #[inline]
    pub fn has_loaded_region(&self, x: i32, y: i32) -> bool {
        let rx = region_x_of(x);
        let ry = region_y_of(y);
        self.get_region(rx, ry).is_some()
    }

    #[inline]
    pub fn loaded_count(&self) -> usize {
        self.regions.values().filter(|v| v.is_some()).count()
    }

    /// Server-frame floor Z query (`raw_z + SERVER_Z_OFFSET`).
    pub fn floor_z(&self, x: i32, y: i32, z: i32) -> Option<i32> {
        let rx = region_x_of(x);
        let ry = region_y_of(y);
        let region = self.get_region(rx, ry)?;
        let (sz, _tag) = region.floor_z_server(x as f32, y as f32, z as f32, L2G2_FLOOR_PROBE_UP)?;
        Some(sz.round() as i32)
    }

    /// Server-frame upward ceiling check (`skill 2025`, `300u`).
    pub fn has_ceiling_within(&self, x: i32, y: i32, z: i32, clearance: i32) -> Option<bool> {
        let rx = region_x_of(x);
        let ry = region_y_of(y);
        let region = self.get_region(rx, ry)?;
        Some(region.has_ceiling_within_server([x as f32, y as f32, z as f32], clearance.max(0) as f32))
    }

    /// Checks stand-point walkability with virtual obstacles evaluated first.
    pub fn stand_point_walkable(
        &self,
        x: i32,
        y: i32,
        z: i32,
        max_z_diff: u32,
        dynamic_world: &GeodataWorld,
    ) -> Option<bool> {
        if dynamic_world.is_in_virtual_obstacle(x, y) {
            return Some(false);
        }
        let rx = region_x_of(x);
        let ry = region_y_of(y);
        let region = self.get_region(rx, ry)?;
        let Some((sz, tag)) =
            region.floor_z_server(x as f32, y as f32, z as f32, L2G2_FLOOR_PROBE_UP)
        else {
            return Some(false);
        };
        if !tag.is_walkable() {
            return Some(false);
        }
        let sz_i = sz.round() as i32;
        Some(sz_i.abs_diff(z) <= max_z_diff)
    }

    /// Finds the nearest walkable point in server coordinates outside virtual obstacles.
    pub fn nearest_walkable_point(
        &self,
        x: i32,
        y: i32,
        z: i32,
        radius: f32,
        dynamic_world: &GeodataWorld,
    ) -> Option<(i32, i32, i32)> {
        let rx = region_x_of(x);
        let ry = region_y_of(y);
        let Some(region) = self.get_region(rx, ry) else {
            return if !dynamic_world.is_in_virtual_obstacle(x, y) {
                Some((x, y, z))
            } else {
                None
            };
        };
        if let Some(pt) = region.nearest_walkable_point_server(
            [x as f32, y as f32, z as f32],
            radius,
            self.min_walk_clearance,
        ) {
            let cand = (pt[0].round() as i32, pt[1].round() as i32, pt[2].round() as i32);
            if !dynamic_world.is_in_virtual_obstacle(cand.0, cand.1) {
                return Some(cand);
            }
        }
        let nm = region.navmesh()?;
        let pos_raw = [x as f32, y as f32, l2g2_core::server_to_raw_z(z as f32)];
        for (_pid, pt_raw, tag, _score) in nm.collect_polys_in_radius(pos_raw, radius) {
            if !tag.is_walkable() {
                continue;
            }
            if !region.has_headroom_at_navmesh_point_raw(pt_raw, self.min_walk_clearance) {
                continue;
            }
            let cx = pt_raw[0].round() as i32;
            let cy = pt_raw[1].round() as i32;
            if dynamic_world.is_in_virtual_obstacle(cx, cy) {
                continue;
            }
            let cz = l2g2_core::raw_to_server_z(pt_raw[2]).round() as i32;
            return Some((cx, cy, cz));
        }
        None
    }

    /// Server-frame LOS query checking dynamic barriers FIRST, then same-cell and
    /// near-2D guards, then calibrated eye-height `STATIC_LOS_BVH` rays.
    pub fn has_line_of_sight(
        &self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        dynamic_world: &GeodataWorld,
        barriers: DynamicBarriers<'_>,
    ) -> bool {
        let (fx, fy, fz) = (f64::from(from.0), f64::from(from.1), f64::from(from.2));
        let (tx, ty, tz) = (f64::from(to.0), f64::from(to.1), f64::from(to.2));

        // 1. Dynamic barriers & virtual obstacles strictly precede static BVH queries.
        if dynamic_world.dynamic_barriers_block_segment(fx, fy, fz, tx, ty, tz, barriers, true)
            || dynamic_world.virtual_obstacles_block_segment(fx, fy, tx, ty)
        {
            return false;
        }

        // 2. Same-16u-cell guard matching legacy semantics while catching floor-vs-roof occlusion.
        let gx = from.0 >> 4;
        let gy = from.1 >> 4;
        let tgx = to.0 >> 4;
        let tgy = to.1 >> 4;
        if gx == tgx && gy == tgy {
            let rx = region_x_of(from.0);
            let ry = region_y_of(from.1);
            let Some(region) = self.get_region(rx, ry) else {
                return if self.fail_closed_missing_regions {
                    false
                } else {
                    los_same_cell_clear(false, from.2, to.2)
                };
            };
            let z0 = region
                .floor_z_server(from.0 as f32, from.1 as f32, from.2 as f32, 32.0)
                .map(|(v, _)| v.round() as i32);
            let z1 = region
                .floor_z_server(to.0 as f32, to.1 as f32, to.2 as f32, 32.0)
                .map(|(v, _)| v.round() as i32);
            if let (Some(a), Some(b)) = (z0, z1)
                && a == b
            {
                return los_same_cell_clear(true, a, b);
            }
            return region.has_line_of_sight_server(
                [from.0 as f32, from.1 as f32, from.2 as f32],
                [to.0 as f32, to.1 as f32, to.2 as f32],
                self.los_eye_offset,
            );
        }

        // 3. Near-2D vertical step guard (`dist < 64u` requires `|dz| <= 64u`).
        let dist_2d = (tx - fx).hypot(ty - fy);
        if dist_2d < 64.0 && !los_near_2d_clear(dist_2d, from.2, to.2) {
            return false;
        }

        // 4. Region-clipped calibrated eye-height BVH raycast.
        let crossed = collect_crossed_regions(fx, fy, tx, ty);
        for (rx, ry, t0, t1) in crossed {
            let Some(region) = self.get_region(rx, ry) else {
                if self.fail_closed_missing_regions {
                    return false;
                }
                continue;
            };
            let p0 = [
                (fx + (tx - fx) * t0) as f32,
                (fy + (ty - fy) * t0) as f32,
                (fz + (tz - fz) * t0) as f32,
            ];
            let p1 = [
                (fx + (tx - fx) * t1) as f32,
                (fy + (ty - fy) * t1) as f32,
                (fz + (tz - fz) * t1) as f32,
            ];
            if !region.has_line_of_sight_server(p0, p1, self.los_eye_offset) {
                return false;
            }
        }
        true
    }

    /// Traces a straight walk in server coordinates with dynamic barriers evaluated FIRST.
    pub fn walk_straight_end(
        &self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        dynamic_world: &GeodataWorld,
        barriers: DynamicBarriers<'_>,
    ) -> (bool, (i32, i32, i32)) {
        let (fx, fy, fz) = (f64::from(from.0), f64::from(from.1), f64::from(from.2));
        let (tx, ty, tz) = (f64::from(to.0), f64::from(to.1), f64::from(to.2));

        // 1. Dynamic barriers & virtual obstacles strictly precede static NavMesh/BVH checks.
        if dynamic_world.dynamic_barriers_block_segment(fx, fy, fz, tx, ty, tz, barriers, false)
            || dynamic_world.virtual_obstacles_block_segment(fx, fy, tx, ty)
        {
            return (false, from);
        }

        let crossed = collect_crossed_regions(fx, fy, tx, ty);
        let mut last_ok = from;
        for (idx, &(rx, ry, t0, t1)) in crossed.iter().enumerate() {
            let Some(region) = self.get_region(rx, ry) else {
                if self.fail_closed_missing_regions {
                    return (false, last_ok);
                }
                let p1 = (
                    (fx + (tx - fx) * t1).round() as i32,
                    (fy + (ty - fy) * t1).round() as i32,
                    (fz + (tz - fz) * t1).round() as i32,
                );
                last_ok = p1;
                continue;
            };
            // Keep sub-segment endpoints strictly inside the tile when crossing seams.
            let seg_len = (tx - fx).hypot(ty - fy).max(1.0);
            let eps_t = (0.5 / seg_len).min((t1 - t0) * 0.25);
            let a_t = if idx > 0 { t0 + eps_t } else { t0 };
            let b_t = if idx + 1 < crossed.len() {
                t1 - eps_t
            } else {
                t1
            };
            let p0 = [
                (fx + (tx - fx) * a_t) as f32,
                (fy + (ty - fy) * a_t) as f32,
                (fz + (tz - fz) * a_t) as f32,
            ];
            let p1 = [
                (fx + (tx - fx) * b_t) as f32,
                (fy + (ty - fy) * b_t) as f32,
                (fz + (tz - fz) * b_t) as f32,
            ];
            let (reached, stop) =
                region.walk_straight_end_server(p0, p1, self.min_walk_clearance);
            let stop_i = (stop[0].round() as i32, stop[1].round() as i32, stop[2].round() as i32);
            if !reached {
                return (false, stop_i);
            }
            last_ok = stop_i;
        }
        (true, to)
    }

    /// Traces a floating/swimming 3D segment in server coordinates strictly
    /// against dynamic barriers, virtual obstacles, and `L2g2Region` `STATIC_LOS_BVH`
    /// without ever touching legacy `.l2j` data.
    pub fn walk_straight_floating_end(
        &self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        surface_height: Option<f64>,
        dynamic_world: &GeodataWorld,
        barriers: DynamicBarriers<'_>,
    ) -> (bool, (i32, i32, i32)) {
        let fx = f64::from(from.0);
        let fy = f64::from(from.1);
        let fz = f64::from(from.2);
        let tx = f64::from(to.0);
        let ty = f64::from(to.1);
        let raw_tz = f64::from(to.2);
        let tz = surface_height.map_or(raw_tz, |sh| raw_tz.min(sh));
        let clamped_to = (to.0, to.1, tz.round() as i32);

        // 1. Dynamic barriers & virtual obstacles strictly precede static BVH queries.
        if dynamic_world.dynamic_barriers_block_segment(fx, fy, fz, tx, ty, tz, barriers, false)
            || dynamic_world.virtual_obstacles_block_segment(fx, fy, tx, ty)
        {
            return (false, from);
        }

        let total_len = ((tx - fx).powi(2) + (ty - fy).powi(2) + (tz - fz).powi(2)).sqrt();
        if !total_len.is_finite() || total_len <= 1e-3 {
            return (true, clamped_to);
        }

        let crossed = collect_crossed_regions(fx, fy, tx, ty);
        let mut last_ok = from;
        for &(rx, ry, t0, t1) in &crossed {
            let p0 = [
                (fx + (tx - fx) * t0) as f32,
                (fy + (ty - fy) * t0) as f32,
                (fz + (tz - fz) * t0) as f32,
            ];
            let p1 = [
                (fx + (tx - fx) * t1) as f32,
                (fy + (ty - fy) * t1) as f32,
                (fz + (tz - fz) * t1) as f32,
            ];
            let Some(region) = self.get_region(rx, ry) else {
                if self.fail_closed_missing_regions {
                    return (false, last_ok);
                }
                last_ok = (
                    p1[0].round() as i32,
                    p1[1].round() as i32,
                    p1[2].round() as i32,
                );
                continue;
            };
            if let Some(hit) = region.raycast_server(p0, p1) {
                let d = [p1[0] - p0[0], p1[1] - p0[1], p1[2] - p0[2]];
                let seg_len = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
                let safe_frac = if seg_len > 1e-4 {
                    ((hit.t - 16.0_f32.min(hit.t)).max(0.0) / seg_len).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let stop = (
                    (p0[0] + d[0] * safe_frac).round() as i32,
                    (p0[1] + d[1] * safe_frac).round() as i32,
                    (p0[2] + d[2] * safe_frac).round() as i32,
                );
                return (false, stop);
            }
            last_ok = (
                p1[0].round() as i32,
                p1[1].round() as i32,
                p1[2].round() as i32,
            );
        }
        (true, clamped_to)
    }

    /// Server-frame safe wyvern dismount check honoring virtual obstacles FIRST
    /// and preferring connected walkable ground over isolated roof-edge islands.
    pub fn safe_dismount_landing(
        &self,
        x: i32,
        y: i32,
        z: i32,
        min_clearance: f32,
        search_radius: f32,
        dynamic_world: &GeodataWorld,
    ) -> DismountOutcome {
        let rx = region_x_of(x);
        let ry = region_y_of(y);
        let Some(region) = self.get_region(rx, ry) else {
            if dynamic_world.is_in_virtual_obstacle(x, y) {
                return DismountOutcome::Deny;
            }
            return if self.fail_closed_missing_regions {
                DismountOutcome::Deny
            } else {
                DismountOutcome::Allow {
                    z: z as f32,
                    tag: SurfaceTag::Walkable,
                }
            };
        };

        let in_virtual = dynamic_world.is_in_virtual_obstacle(x, y);
        if !in_virtual {
            let outcome = region.safe_dismount_landing_server(
                [x as f32, y as f32, z as f32],
                min_clearance,
                search_radius,
            );
            match outcome {
                DismountOutcome::Relocate {
                    x: rx_p,
                    y: ry_p,
                    ..
                } if dynamic_world.is_in_virtual_obstacle(rx_p.round() as i32, ry_p.round() as i32) =>
                {
                    // Fall through to filtered candidate search below.
                }
                other => return other,
            }
        }

        if search_radius <= 0.0 {
            return DismountOutcome::Deny;
        }
        let Some(nm) = region.navmesh() else {
            return DismountOutcome::Deny;
        };
        let enforce_component = nm.poly_count() >= MIN_RELOCATE_COMPONENT_POLYS;
        let pos_raw = [x as f32, y as f32, l2g2_core::server_to_raw_z(z as f32)];
        for (pid, pt_raw, tag, _score) in nm.collect_polys_in_radius(pos_raw, search_radius) {
            if !tag.is_safe_landing() {
                continue;
            }
            if enforce_component && !nm.is_in_safe_component(pid, MIN_RELOCATE_COMPONENT_POLYS) {
                continue;
            }
            if !region.has_headroom_at_navmesh_point_raw(pt_raw, min_clearance) {
                continue;
            }
            if dynamic_world.is_in_virtual_obstacle(pt_raw[0].round() as i32, pt_raw[1].round() as i32) {
                continue;
            }
            return DismountOutcome::Relocate {
                x: pt_raw[0],
                y: pt_raw[1],
                z: l2g2_core::raw_to_server_z(pt_raw[2]),
                tag,
            };
        }
        DismountOutcome::Deny
    }

    /// Server-frame pathfinding over `.l2g2` NavMesh, validating that no segment
    /// crosses a closed dynamic barrier or virtual obstacle.
    pub fn find_path(
        &self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        max_nodes: u32,
        dynamic_world: &GeodataWorld,
        barriers: DynamicBarriers<'_>,
    ) -> Option<Vec<(i32, i32, i32)>> {
        let (fx, fy, fz) = (f64::from(from.0), f64::from(from.1), f64::from(from.2));
        let (tx, ty, tz) = (f64::from(to.0), f64::from(to.1), f64::from(to.2));
        let crossed = collect_crossed_regions(fx, fy, tx, ty);

        let validate_segments = |pts: &[(i32, i32, i32)]| -> bool {
            pts.windows(2).all(|w| {
                let (a, b) = (w[0], w[1]);
                !dynamic_world.dynamic_barriers_block_segment(
                    f64::from(a.0),
                    f64::from(a.1),
                    f64::from(a.2),
                    f64::from(b.0),
                    f64::from(b.1),
                    f64::from(b.2),
                    barriers,
                    false,
                ) && !dynamic_world.virtual_obstacles_block_segment(
                    f64::from(a.0),
                    f64::from(a.1),
                    f64::from(b.0),
                    f64::from(b.1),
                )
            })
        };

        if crossed.len() == 1 {
            let (rx, ry, _, _) = crossed[0];
            let region = self.get_region(rx, ry)?;
            let raw_pts = region.find_path_server(
                [from.0 as f32, from.1 as f32, from.2 as f32],
                [to.0 as f32, to.1 as f32, to.2 as f32],
                self.min_walk_clearance,
                max_nodes as usize,
            )?;
            let out: Vec<(i32, i32, i32)> = raw_pts
                .into_iter()
                .map(|p| (p[0].round() as i32, p[1].round() as i32, p[2].round() as i32))
                .collect();
            return validate_segments(&out).then_some(out);
        }

        // Fast cross-region straight-walk check.
        if self.walk_straight_end(from, to, dynamic_world, barriers).0 {
            return Some(vec![from, to]);
        }

        // Two-region seam stitch when both adjacent regions are loaded.
        if crossed.len() == 2 {
            let (rx0, ry0, _, t_seam) = crossed[0];
            let (rx1, ry1, _, _) = crossed[1];
            let r0 = self.get_region(rx0, ry0)?;
            let r1 = self.get_region(rx1, ry1)?;
            let seg_len = (tx - fx).hypot(ty - fy).max(1.0);
            let eps = (1.0 / seg_len).min(0.25);
            let t_a = (t_seam - eps).max(0.0);
            let t_b = (t_seam + eps).min(1.0);
            let mid_a = [
                (fx + (tx - fx) * t_a) as f32,
                (fy + (ty - fy) * t_a) as f32,
                (fz + (tz - fz) * t_a) as f32,
            ];
            let mid_b = [
                (fx + (tx - fx) * t_b) as f32,
                (fy + (ty - fy) * t_b) as f32,
                (fz + (tz - fz) * t_b) as f32,
            ];
            let half_budget = (max_nodes as usize / 2).max(1);
            let p0 = r0.find_path_server(
                [from.0 as f32, from.1 as f32, from.2 as f32],
                mid_a,
                self.min_walk_clearance,
                half_budget,
            )?;
            let p1 = r1.find_path_server(
                mid_b,
                [to.0 as f32, to.1 as f32, to.2 as f32],
                self.min_walk_clearance,
                half_budget,
            )?;
            let mut out: Vec<(i32, i32, i32)> = p0
                .into_iter()
                .chain(p1)
                .map(|p| (p[0].round() as i32, p[1].round() as i32, p[2].round() as i32))
                .collect();
            out.dedup();
            return validate_segments(&out).then_some(out);
        }

        None
    }
}

/// Combined [`GeodataBackend`] pairing [`L2g2Backend`] with a [`GeodataWorld`]
/// holding dynamic barriers and virtual obstacles.
pub struct L2g2WithBarriers<'a> {
    backend: &'a mut L2g2Backend,
    dynamic_world: &'a GeodataWorld,
}

impl<'a> L2g2WithBarriers<'a> {
    #[inline]
    pub fn new(backend: &'a mut L2g2Backend, dynamic_world: &'a GeodataWorld) -> Self {
        Self {
            backend,
            dynamic_world,
        }
    }
}

impl GeodataBackend for L2g2WithBarriers<'_> {
    #[inline]
    fn format(&self) -> GeodataFormat {
        GeodataFormat::L2g2
    }

    #[inline]
    fn has_region_for(&mut self, x: i32, y: i32) -> bool {
        self.backend.has_loaded_region(x, y)
    }

    #[inline]
    fn floor_z(&mut self, x: i32, y: i32, z: i32) -> Option<i32> {
        self.backend.floor_z(x, y, z)
    }

    #[inline]
    fn has_ceiling_within(&mut self, x: i32, y: i32, z: i32, clearance: i32) -> Option<bool> {
        self.backend.has_ceiling_within(x, y, z, clearance)
    }

    #[inline]
    fn stand_point_walkable(&mut self, x: i32, y: i32, z: i32, max_z_diff: u32) -> Option<bool> {
        self.backend
            .stand_point_walkable(x, y, z, max_z_diff, self.dynamic_world)
    }

    #[inline]
    fn has_line_of_sight(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        barriers: DynamicBarriers<'_>,
    ) -> bool {
        self.backend
            .has_line_of_sight(from, to, self.dynamic_world, barriers)
    }

    #[inline]
    fn walk_straight_end(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        barriers: DynamicBarriers<'_>,
    ) -> (bool, (i32, i32, i32)) {
        self.backend
            .walk_straight_end(from, to, self.dynamic_world, barriers)
    }

    #[inline]
    fn safe_dismount_landing(
        &mut self,
        x: i32,
        y: i32,
        z: i32,
        min_clearance: f32,
        search_radius: f32,
    ) -> DismountOutcome {
        self.backend.safe_dismount_landing(
            x,
            y,
            z,
            min_clearance,
            search_radius,
            self.dynamic_world,
        )
    }

    #[inline]
    fn find_path(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        max_nodes: u32,
        _goal_radius: f64,
        _goal_z_tolerance: f64,
        barriers: DynamicBarriers<'_>,
    ) -> Option<Vec<(i32, i32, i32)>> {
        self.backend
            .find_path(from, to, max_nodes, self.dynamic_world, barriers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use l2g2_core::{
        BvhData, BvhNodeF32, BvhNodes, BvhVertices, EncodeHeaderParams, L2G2_SCHEMA_MAJOR,
        L2G2_SCHEMA_MINOR, SEC_FLAG_REQUIRED, SECTION_KIND_STATIC_LOS_BVH, ZFrame,
        encode_container,
    };

    #[test]
    fn l2g2_walk_straight_floating_uses_bvh_without_l2j_fallback() {
        let origin_min = [0.0f32, 0.0, -100.0];
        let aabb_max = [512.0f32, 512.0, 400.0];
        let (scale, inv_scale) = BvhData::compute_region_scaling(origin_min, aabb_max);
        let verts = vec![
            [0.0, 0.0, 0.0],
            [512.0, 0.0, 0.0],
            [512.0, 512.0, 0.0],
            [0.0, 512.0, 0.0],
            [200.0, 0.0, -100.0],
            [200.0, 512.0, -100.0],
            [200.0, 512.0, 400.0],
            [200.0, 0.0, 400.0],
        ];
        let indices = vec![[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7]];
        let bvh = BvhData {
            origin_min,
            aabb_max,
            scale,
            inv_scale,
            max_quant_error_ue2: 0.0,
            max_depth: 0,
            nodes: BvhNodes::F32(vec![BvhNodeF32 {
                min: origin_min,
                max: aabb_max,
                first_or_right: 0,
                count: indices.len() as u32,
            }]),
            vertices: BvhVertices::F32(verts),
            indices,
            tri_meta: None,
            raw_vertex_count: 12,
        };
        let mut bvh_bytes = Vec::new();
        bvh.encode_payload(&mut bvh_bytes);
        let bytes = encode_container(
            EncodeHeaderParams {
                schema_major: L2G2_SCHEMA_MAJOR,
                schema_minor: L2G2_SCHEMA_MINOR,
                rx: 20,
                ry: 18,
                z_frame: ZFrame::RawUe2,
                cs: 8,
                ch: 2,
                max_slope_deg_x100: 4557,
                min_clearance_u: 46,
                z_origin_raw: -100,
                z_span_raw: 500,
            },
            &[(SECTION_KIND_STATIC_LOS_BVH, SEC_FLAG_REQUIRED, bvh_bytes)],
        );
        let region = Arc::new(L2g2Region::from_bytes(&bytes).expect("decode synthetic l2g2"));

        let mut backend = L2g2Backend::new();
        backend.set_fail_closed_missing_regions(true);
        backend.register_shared_region(20, 18, region);

        let mut world = GeodataWorld::new();
        world
            .set_garden_of_eva_doors(vec![[100.0, 50.0, 0.0, 100.0, 150.0, 200.0]])
            .unwrap();
        let open_barriers = DynamicBarriers {
            garden_closed: false,
            siege_masks: &[],
            clan_hall_closed_mask: 0,
        };
        let closed_barriers = DynamicBarriers {
            garden_closed: true,
            siege_masks: &[],
            clan_hall_closed_mask: 0,
        };

        assert_eq!(
            backend.walk_straight_floating_end((50, 100, 100), (150, 100, 100), None, &world, open_barriers),
            (true, (150, 100, 100))
        );
        assert_eq!(
            backend.walk_straight_floating_end((50, 100, 100), (150, 100, 220), Some(120.0), &world, open_barriers),
            (true, (150, 100, 120))
        );
        let (reached, stop) = backend.walk_straight_floating_end(
            (50, 100, 100),
            (300, 100, 100),
            None,
            &world,
            open_barriers,
        );
        assert!(!reached, "underwater cliff at x=200 must block swim");
        assert!(stop.0 < 200, "stop x must stay before cliff, got {stop:?}");
        assert_eq!(
            backend.walk_straight_floating_end((50, 100, 100), (150, 100, 100), None, &world, closed_barriers),
            (false, (50, 100, 100))
        );
    }
}
