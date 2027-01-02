//! Dual-mode geodata backend abstraction supporting legacy `.l2j`, runtime `.l2g2`,
//! and bounded A/B shadow comparison (`l2j` authoritative + `l2g2` telemetry).
//!
//! All coordinates crossing [`GeodataBackend`] and [`L2g2Backend`] APIs are strictly in
//! server standing space (`server_z = raw_z + SERVER_Z_OFFSET`). Conversion to/from
//! raw UE2 space happens strictly inside `L2g2Region::*_server` calls.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use l2g2_core::{
    DROP_FLAG_BOT_ALLOWED, DismountOutcome, DropKind, DropRecord, L2g2Region,
    MIN_RELOCATE_COMPONENT_POLYS, NavMeshData, NavMeshDetail, REGION_WORLD_SIZE, SurfaceTag,
    edge_endpoints_and_outward_normal_xy, raw_to_server_z, server_to_raw_z,
};

use crate::{
    DynamicBarriers, FindPathOutcome, FindPathOptions, GeodataWorld, LosOutcome,
    WalkStraightOutcome, los_near_2d_clear, los_same_cell_clear, region_x_of, region_y_of,
};

/// Default calibrated eye height offset (raw UE2 units) for `STATIC_LOS_BVH` rays
/// (inside the calibrated `40u..=50u` chest/eye band; matches `l2-geo-viewer`).
pub const L2G2_LOS_EYE_OFFSET: f32 = 48.0;

/// Converts a UE2 collision half-height (`collision_size`) to a calibrated
/// LOS eye-height offset (`2.0 * collision_size`, clamped to `[8.0, 200.0]`).
/// Falls back to [`L2G2_LOS_EYE_OFFSET`] when `collision_size` is non-finite or `<= 0.0`.
#[inline]
pub fn los_eye_offset_for_size(collision_size: f64) -> f32 {
    if !collision_size.is_finite() || collision_size <= 0.0 {
        return L2G2_LOS_EYE_OFFSET;
    }
    ((collision_size * 2.0) as f32).clamp(8.0, 200.0)
}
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
/// Maximum terrain-following steps per region in `trace_floating_region_server`.
const MAX_FLOATING_STEPS: usize = 640;
/// Maximum downward offset below a walkable BVH slab allowed when snapping
/// `has_ceiling_within` onto a double-slab floor (`-4..-5u` embeds).
const CEILING_FLOOR_SNAP_MAX_UP: f32 = 8.0;
/// Seabed penetration tolerance inside loaded `RWV1` water volumes.
const WATER_SEABED_BELOW_TOL: f32 = 8.0;
/// Maximum regions traversed in a stitched multi-region `.l2g2` path.
const MAX_MULTI_REGION_HOPS: usize = 8;
/// Minimum XY dot product between movement direction and outward drop-edge normal.
const DROP_DIR_DOT_MIN: f32 = 0.35;
/// Vertical clearance offset (UE2 units) added to drop arc endpoints/apex.
const DROP_ARC_CLEARANCE_Z_U: f32 = 24.0;
/// Outward horizontal scan distance (UE2 units) for crest-aware brow height sampling.
const DROP_BROW_SCAN_DIST_U: f32 = 24.0;
/// Maximum brow rise (UE2 units) above edge Z considered part of the launch crest.
const DROP_BROW_MAX_RISE_U: f32 = 28.0;
/// Swept-sphere clearance radius (UE2 units) for coastal `NO_POLY` drop checks.
const DROP_SPHERE_RADIUS_U: f32 = 16.0;
/// Maximum horizontal bound (UE2 units) for bounded mid-slope `NO_POLY` click fallback.
const MID_SLOPE_MAX_HORIZ_U: f32 = 160.0;
/// Maximum lateral corridor distance (UE2 units) for mid-slope `NO_POLY` click fallback.
const MID_SLOPE_MAX_PERP_U: f32 = 64.0;
/// Maximum horizontal shelf span (UE2 units) for coastal `NO_POLY` drop fallback into `RWV1`.
pub const COASTAL_DROP_MAX_HORIZ_U: f32 = 48.0;
/// Maximum vertical drop (UE2 units) from coastal `NO_POLY` shelf to `RWV1` water surface.
pub const COASTAL_DROP_MAX_VERT_U: f32 = 160.0;
/// Maximum sequential `RDO1` drops allowed in a single straight-walk query.
const MAX_DROP_HOPS: usize = 4;

/// Metadata describing an `RDO1` drop-link traversed during a player straight walk.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DropStepInfo {
    pub from_poly: u32,
    pub to_poly: u32,
    pub kind: DropKind,
    pub drop_height_u: u16,
    pub water_depth_u: u16,
    pub land_pos_raw: [f32; 3],
}

/// Result of [`L2g2Backend::walk_straight_end_with_drops`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GeoWalkResult {
    pub reached: bool,
    pub end_pos: [f64; 3],
    pub drop_used: Option<DropStepInfo>,
}

#[inline]
fn point_to_segment_dist_xy(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let abx = b[0] - a[0];
    let aby = b[1] - a[1];
    let len_sq = abx * abx + aby * aby;
    let t = if len_sq > 1e-6 {
        (((p[0] - a[0]) * abx + (p[1] - a[1]) * aby) / len_sq).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let cx = a[0] + abx * t;
    let cy = a[1] + aby * t;
    (p[0] - cx).hypot(p[1] - cy)
}

#[inline]
fn crest_aware_brow_z_raw(
    region: &L2g2Region,
    origin_xy: [f32; 2],
    entry_z: f32,
    dir_xy: [f32; 2],
) -> f32 {
    let mut max_brow_z = entry_z;
    for d in [8.0f32, 16.0, DROP_BROW_SCAN_DIST_U] {
        let px = origin_xy[0] + dir_xy[0] * d;
        let py = origin_xy[1] + dir_xy[1] * d;
        if let Some((fz, _tag)) = region.floor_z_raw(px, py, entry_z, DROP_BROW_MAX_RISE_U)
            && fz.is_finite()
            && fz <= entry_z + DROP_BROW_MAX_RISE_U
            && fz > max_brow_z
        {
            max_brow_z = fz;
        }
    }
    max_brow_z
}

#[inline]
fn drop_arc_barriers_clear(
    start_raw: [f32; 3],
    land_raw: [f32; 3],
    max_brow_z: f32,
    dynamic_world: &GeodataWorld,
    barriers: DynamicBarriers<'_>,
) -> bool {
    let launch_z = max_brow_z + DROP_ARC_CLEARANCE_Z_U;
    let apex_z = max_brow_z.max(land_raw[2]) + DROP_ARC_CLEARANCE_Z_U;
    let land_z = land_raw[2] + DROP_ARC_CLEARANCE_Z_U;
    let p_start = [start_raw[0], start_raw[1], raw_to_server_z(launch_z)];
    let p_apex = [land_raw[0], land_raw[1], raw_to_server_z(apex_z)];
    let p_land = [land_raw[0], land_raw[1], raw_to_server_z(land_z)];
    !dynamic_world.dynamic_barriers_block_segment(
        f64::from(p_start[0]),
        f64::from(p_start[1]),
        f64::from(p_start[2]),
        f64::from(p_apex[0]),
        f64::from(p_apex[1]),
        f64::from(p_apex[2]),
        barriers,
        false,
    ) && !dynamic_world.dynamic_barriers_block_segment(
        f64::from(p_apex[0]),
        f64::from(p_apex[1]),
        f64::from(p_apex[2]),
        f64::from(p_land[0]),
        f64::from(p_land[1]),
        f64::from(p_land[2]),
        barriers,
        false,
    )
}

#[inline]
fn resolve_drop_land_pos_raw(
    rec: &DropRecord,
    nm: &NavMeshData,
    detail: Option<&NavMeshDetail>,
) -> [f32; 3] {
    let [lx, ly] = rec.land_world_xy(nm);
    let rec_z = f32::from(rec.land_z_raw);
    let surf_z = nm.poly_surface_z_at_xy(rec.to_poly, lx, ly, detail);
    let lz = if surf_z.is_finite() && (surf_z - rec_z).abs() <= l2g2_core::LAND_Z_MATCH_TOL_U {
        surf_z
    } else {
        rec_z
    };
    [lx, ly, lz]
}

#[inline]
fn drop_severity(kind: DropKind) -> u8 {
    match kind {
        DropKind::DamagingDrop => 3,
        DropKind::WaterJump => 2,
        DropKind::SafeDrop => 1,
        DropKind::SlopeSlide => 0,
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn is_mid_slope_click_for_drop(
    rec: &DropRecord,
    nm: &NavMeshData,
    detail: Option<&NavMeshDetail>,
    stop_raw: [f32; 3],
    entry_raw: [f32; 3],
    land_raw: [f32; 3],
    target_raw: [f32; 3],
    max_step_dz: f32,
) -> bool {
    if !matches!(rec.kind, DropKind::SlopeSlide | DropKind::SafeDrop) {
        return false;
    }
    if nm
        .find_poly_containing_xy_near_z_with_detail(target_raw, max_step_dz, detail)
        .is_some()
    {
        return false;
    }
    // Strictly downward: never snap upward clicks or climbs onto a drop link.
    if target_raw[2] > stop_raw[2] + 4.0 || land_raw[2] >= stop_raw[2] - 20.0 {
        return false;
    }
    let cs = f32::from(nm.cs).max(8.0);
    let entry_to_land = (land_raw[0] - entry_raw[0]).hypot(land_raw[1] - entry_raw[1]);
    let stop_to_target = (target_raw[0] - stop_raw[0]).hypot(target_raw[1] - stop_raw[1]);
    let target_to_land = (land_raw[0] - target_raw[0]).hypot(land_raw[1] - target_raw[1]);
    if entry_to_land > MID_SLOPE_MAX_HORIZ_U + cs
        || stop_to_target > MID_SLOPE_MAX_HORIZ_U
        || target_to_land > MID_SLOPE_MAX_HORIZ_U + cs
    {
        return false;
    }
    let ddx = land_raw[0] - stop_raw[0];
    let ddy = land_raw[1] - stop_raw[1];
    let drop_len = ddx.hypot(ddy);
    if !drop_len.is_finite() || drop_len < 1e-3 {
        return false;
    }
    let ux = ddx / drop_len;
    let uy = ddy / drop_len;
    let tx = target_raw[0] - stop_raw[0];
    let ty = target_raw[1] - stop_raw[1];
    let proj = tx * ux + ty * uy;
    let perp = (tx * uy - ty * ux).abs();
    proj >= -cs && proj <= drop_len + cs * 2.0 && perp <= MID_SLOPE_MAX_PERP_U
}
/// Maximum region states expanded during multi-region best-first search.
const MAX_MULTI_REGION_EXPANDED: usize = 32;
/// Maximum distinct region chains attempted per multi-region query.
const MAX_REGION_CHAINS: usize = 4;
/// Maximum candidate seam portals tested across a single adjacent region border.
const MAX_SEAM_PORTALS_PER_EDGE: usize = 8;
/// Maximum single-region A* calls allowed across all candidate multi-region stitches.
const MAX_MULTI_REGION_STITCH_CALLS: usize = 32;
/// Inset inside each adjacent region when synthesizing seam portal endpoints (UE2 units).
const SEAM_INSET_UE2: f32 = 16.0;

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
    fn has_line_of_sight_with_eye_offsets(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        _from_eye: f32,
        _to_eye: f32,
        barriers: DynamicBarriers<'_>,
    ) -> bool {
        self.has_line_of_sight(from, to, barriers)
    }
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
    if out.first().map(|e| (e.0, e.1)) != Some((srx, sry)) && out.len() < MAX_CROSSED_REGIONS {
        out.insert(0, (srx, sry, 0.0, 0.0));
    }
    if out.last().map(|e| (e.0, e.1)) != Some((erx, ery)) && out.len() < MAX_CROSSED_REGIONS {
        out.push((erx, ery, 1.0, 1.0));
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
    /// Snaps points embedded slightly (`<= 8u`) beneath a walkable double-slab
    /// BVH floor upward before casting the headroom ray so they do not self-hit
    /// the slab they stand inside.
    pub fn has_ceiling_within(&self, x: i32, y: i32, z: i32, clearance: i32) -> Option<bool> {
        let rx = region_x_of(x);
        let ry = region_y_of(y);
        let region = self.get_region(rx, ry)?;
        let mut probe_z = z as f32;
        if let Some((fz, tag)) =
            region.floor_z_server(x as f32, y as f32, probe_z, CEILING_FLOOR_SNAP_MAX_UP)
            && tag.is_walkable()
            && fz > probe_z
            && fz - probe_z <= CEILING_FLOOR_SNAP_MAX_UP
        {
            probe_z = fz;
        }
        Some(region.has_ceiling_within_server([x as f32, y as f32, probe_z], clearance.max(0) as f32))
    }

    /// Checks stand-point walkability with virtual obstacles evaluated first.
    ///
    /// When `max_z_diff == u32::MAX` and `(x, y, z)` lies strictly inside a loaded
    /// `RWV1` water volume, allows swimming above non-NavMesh seabed (`DetachedFlat`)
    /// while still rejecting points strictly beneath the BVH seabed floor.
    /// Surface-band click tolerance (`+1u..=+16u`) must be clamped to the water
    /// surface by the caller before querying here so low non-walkable slabs above
    /// water cannot bypass `tag.is_walkable()`.
    ///
    /// Non-water `DetachedFlat`, cliffs, and single-sided upper decks remain rejected
    /// via `L2g2Region::floor_z_server` / `classify_hit_point`.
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
        if max_z_diff == u32::MAX
            && region
                .water_volume_at_server(x as f32, y as f32, z as f32)
                .is_some()
        {
            if let Some((fz, _tag)) =
                region.floor_z_server(x as f32, y as f32, z as f32, L2G2_FLOOR_PROBE_UP)
                && (z as f32) < fz - WATER_SEABED_BELOW_TOL
            {
                return Some(false);
            }
            return Some(true);
        }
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

    /// Bounded off-mesh recovery in server coordinates using
    /// [`L2g2Region::recover_off_mesh_server`], refusing any transition blocked by
    /// dynamic barriers, virtual obstacles, or static BVH walls/doors.
    pub fn recover_off_mesh(
        &self,
        x: i32,
        y: i32,
        z: i32,
        dynamic_world: &GeodataWorld,
        barriers: DynamicBarriers<'_>,
    ) -> Option<(i32, i32, i32)> {
        let rx = region_x_of(x);
        let ry = region_y_of(y);
        let region = self.get_region(rx, ry)?;
        let rec = region.recover_off_mesh_server(
            [x as f32, y as f32, z as f32],
            self.min_walk_clearance,
            |from_s, to_s| {
                !dynamic_world.dynamic_barriers_block_segment(
                    f64::from(from_s[0]),
                    f64::from(from_s[1]),
                    f64::from(from_s[2]),
                    f64::from(to_s[0]),
                    f64::from(to_s[1]),
                    f64::from(to_s[2]),
                    barriers,
                    false,
                ) && !dynamic_world.virtual_obstacles_block_segment(
                    f64::from(from_s[0]),
                    f64::from(from_s[1]),
                    f64::from(to_s[0]),
                    f64::from(to_s[1]),
                )
            },
        )?;
        let cand = (
            rec.pos[0].round() as i32,
            rec.pos[1].round() as i32,
            rec.pos[2].round() as i32,
        );
        if dynamic_world.is_in_virtual_obstacle(cand.0, cand.1) {
            return None;
        }
        Some(cand)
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
        for (_pid, pt_raw, tag, _score) in
            nm.collect_polys_in_radius_with_detail(pos_raw, radius, region.detail_mesh())
        {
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
        self.has_line_of_sight_with_eye_offsets(
            from,
            to,
            self.los_eye_offset,
            self.los_eye_offset,
            dynamic_world,
            barriers,
        )
    }

    /// Server-frame LOS query with independent source/target eye offsets, checking
    /// dynamic barriers FIRST, then same-cell and near-2D guards, then BVH rays
    /// with `±1.5u` seam overlap probes across crossed region borders.
    pub fn has_line_of_sight_with_eye_offsets(
        &self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        from_eye: f32,
        to_eye: f32,
        dynamic_world: &GeodataWorld,
        barriers: DynamicBarriers<'_>,
    ) -> bool {
        let (fx, fy, fz) = (f64::from(from.0), f64::from(from.1), f64::from(from.2));
        let (tx, ty, tz) = (f64::from(to.0), f64::from(to.1), f64::from(to.2));
        let fe = if from_eye.is_finite() && from_eye >= 0.0 {
            from_eye
        } else {
            self.los_eye_offset
        };
        let te = if to_eye.is_finite() && to_eye >= 0.0 {
            to_eye
        } else {
            self.los_eye_offset
        };

        // 1. Dynamic barriers & virtual obstacles strictly precede static BVH queries.
        if dynamic_world.dynamic_barriers_block_segment(fx, fy, fz, tx, ty, tz, barriers, true)
            || dynamic_world.virtual_obstacles_block_segment(fx, fy, tx, ty)
        {
            return false;
        }

        // 2. Same-16u-cell guard: only short-circuit identical positions/eyes; otherwise
        //    raycast BVH so thin walls or ceilings inside one 16u cell still block.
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
            if from.0 == to.0 && from.1 == to.1 && from.2 == to.2 && (fe - te).abs() <= 1e-3 {
                let z0 = region
                    .floor_z_server(from.0 as f32, from.1 as f32, from.2 as f32, 32.0)
                    .map(|(v, _)| v.round() as i32);
                if let Some(a) = z0 {
                    return los_same_cell_clear(true, a, a);
                }
            }
            return region
                .raycast_server(
                    [from.0 as f32, from.1 as f32, from.2 as f32 + fe],
                    [to.0 as f32, to.1 as f32, to.2 as f32 + te],
                )
                .is_none();
        }

        // 3. Near-2D vertical step guard (`dist < 64u` requires `|dz| <= 64u`).
        let dist_2d = (tx - fx).hypot(ty - fy);
        if dist_2d < 64.0 && !los_near_2d_clear(dist_2d, from.2, to.2) {
            return false;
        }

        // 4. Region-clipped eye-height BVH raycast with `±1.5u` seam overlap probes.
        let seg_len = dist_2d.max(1.0);
        let pad_t = (1.5 / seg_len).min(0.25);
        let crossed = collect_crossed_regions(fx, fy, tx, ty);
        let eye_at = |t: f64| -> f64 { f64::from(fe) + (f64::from(te) - f64::from(fe)) * t };
        let point_at = |t: f64| -> [f32; 3] {
            [
                (fx + (tx - fx) * t) as f32,
                (fy + (ty - fy) * t) as f32,
                (fz + (tz - fz) * t + eye_at(t)) as f32,
            ]
        };
        for (idx, &(rx, ry, t0, t1)) in crossed.iter().enumerate() {
            let Some(region) = self.get_region(rx, ry) else {
                if self.fail_closed_missing_regions {
                    return false;
                }
                continue;
            };
            let p0 = point_at(t0);
            let p1 = point_at(t1);
            if t1 > t0 && region.raycast_server(p0, p1).is_some() {
                return false;
            }
            if crossed.len() > 1 {
                if idx + 1 < crossed.len() {
                    let s0 = (t1 - pad_t).max(0.0);
                    let s1 = (t1 + pad_t).min(1.0);
                    if region.raycast_server(point_at(s0), point_at(s1)).is_some() {
                        return false;
                    }
                }
                if idx > 0 {
                    let s0 = (t0 - pad_t).max(0.0);
                    let s1 = (t0 + pad_t).min(1.0);
                    if region.raycast_server(point_at(s0), point_at(s1)).is_some() {
                        return false;
                    }
                }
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
        let mut cur_z = fz as f32;
        for (idx, &(rx, ry, t0, t1)) in crossed.iter().enumerate() {
            let Some(region) = self.get_region(rx, ry) else {
                if self.fail_closed_missing_regions {
                    return (false, last_ok);
                }
                let p1 = (
                    (fx + (tx - fx) * t1).floor() as i32,
                    (fy + (ty - fy) * t1).floor() as i32,
                    (fz + (tz - fz) * t1).round() as i32,
                );
                cur_z = (fz + (tz - fz) * t1) as f32;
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
            let p0_x = (fx + (tx - fx) * a_t) as f32;
            let p0_y = (fy + (ty - fy) * a_t) as f32;
            let p0_z = if idx > 0 {
                region
                    .floor_z_server(p0_x, p0_y, cur_z, L2G2_FLOOR_PROBE_UP)
                    .map_or((fz + (tz - fz) * a_t) as f32, |(gz, _)| gz)
            } else {
                (fz + (tz - fz) * a_t) as f32
            };
            let p0 = [p0_x, p0_y, p0_z];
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
            cur_z = stop[2];
            // Bridge the `+-0.5u` tile-inset gap against `region`'s BVH so thin static
            // walls sitting right on a region border cannot be slipped through.
            if crossed.len() > 1 {
                let probe_h = (self.min_walk_clearance * 0.5).clamp(4.0, 24.0);
                let pad_t = (1.5 / seg_len).min(0.25);
                if idx + 1 < crossed.len() {
                    let s0 = (t1 - pad_t).max(0.0);
                    let s1 = (t1 + pad_t).min(1.0);
                    let a = [
                        (fx + (tx - fx) * s0) as f32,
                        (fy + (ty - fy) * s0) as f32,
                        (fz + (tz - fz) * s0) as f32 + probe_h,
                    ];
                    let b = [
                        (fx + (tx - fx) * s1) as f32,
                        (fy + (ty - fy) * s1) as f32,
                        (fz + (tz - fz) * s1) as f32 + probe_h,
                    ];
                    if region.raycast_server(a, b).is_some() {
                        return (false, stop_i);
                    }
                }
                if idx > 0 {
                    let s0 = (t0 - pad_t).max(0.0);
                    let s1 = (t0 + pad_t).min(1.0);
                    let a = [
                        (fx + (tx - fx) * s0) as f32,
                        (fy + (ty - fy) * s0) as f32,
                        (fz + (tz - fz) * s0) as f32 + probe_h,
                    ];
                    let b = [
                        (fx + (tx - fx) * s1) as f32,
                        (fy + (ty - fy) * s1) as f32,
                        (fz + (tz - fz) * s1) as f32 + probe_h,
                    ];
                    if region.raycast_server(a, b).is_some() {
                        return (false, last_ok);
                    }
                }
            }
            last_ok = stop_i;
        }
        (true, to)
    }

    /// Traces a straight-line walk in server coordinates with optional directed `RDO1`
    /// drop-link traversal and bounded player-only mid-slope `NO_POLY` click snapping.
    ///
    /// When `allow_drops == false`, delegates directly to [`Self::walk_straight_end`] so
    /// bots, NPCs, combat, and fear-flee remain strictly cliff-safe.
    #[allow(clippy::too_many_arguments)]
    pub fn walk_straight_end_with_drops(
        &self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        allow_drops: bool,
        is_player: bool,
        dynamic_world: &GeodataWorld,
        barriers: DynamicBarriers<'_>,
    ) -> GeoWalkResult {
        if !allow_drops {
            let (reached, end) = self.walk_straight_end(from, to, dynamic_world, barriers);
            return GeoWalkResult {
                reached,
                end_pos: [f64::from(end.0), f64::from(end.1), f64::from(end.2)],
                drop_used: None,
            };
        }

        let (fx, fy, fz) = (f64::from(from.0), f64::from(from.1), f64::from(from.2));
        let (tx, ty, tz) = (f64::from(to.0), f64::from(to.1), f64::from(to.2));
        let seg_len = (tx - fx).hypot(ty - fy).max(1.0);
        let crossed = collect_crossed_regions(fx, fy, tx, ty);
        let mut last_ok = [fx, fy, fz];
        let mut cur_z = fz as f32;
        let mut drop_used: Option<DropStepInfo> = None;

        let horiz_blocked = |a_raw: [f32; 3], b_raw: [f32; 3]| -> bool {
            let az = raw_to_server_z(a_raw[2]);
            let bz = raw_to_server_z(b_raw[2]);
            dynamic_world.dynamic_barriers_block_segment(
                f64::from(a_raw[0]),
                f64::from(a_raw[1]),
                f64::from(az),
                f64::from(b_raw[0]),
                f64::from(b_raw[1]),
                f64::from(bz),
                barriers,
                false,
            ) || dynamic_world.virtual_obstacles_block_segment(
                f64::from(a_raw[0]),
                f64::from(a_raw[1]),
                f64::from(b_raw[0]),
                f64::from(b_raw[1]),
            )
        };

        for (idx, &(rx, ry, t0, t1)) in crossed.iter().enumerate() {
            let Some(region) = self.get_region(rx, ry) else {
                if self.fail_closed_missing_regions {
                    return GeoWalkResult {
                        reached: false,
                        end_pos: last_ok,
                        drop_used,
                    };
                }
                let nx = fx + (tx - fx) * t1;
                let ny = fy + (ty - fy) * t1;
                let nz = fz + (tz - fz) * t1;
                cur_z = nz as f32;
                last_ok = [nx, ny, nz];
                continue;
            };

            let eps_t = (0.5 / seg_len).min((t1 - t0) * 0.25);
            let a_t = if idx > 0 { t0 + eps_t } else { t0 };
            let b_t = if idx + 1 < crossed.len() {
                t1 - eps_t
            } else {
                t1
            };
            let p0_x = (fx + (tx - fx) * a_t) as f32;
            let p0_y = (fy + (ty - fy) * a_t) as f32;
            let p0_z = if idx > 0 {
                region
                    .floor_z_server(p0_x, p0_y, cur_z, L2G2_FLOOR_PROBE_UP)
                    .map_or((fz + (tz - fz) * a_t) as f32, |(gz, _)| gz)
            } else {
                (fz + (tz - fz) * a_t) as f32
            };
            let mut cur_raw = [p0_x, p0_y, server_to_raw_z(p0_z)];
            let target_raw = [
                (fx + (tx - fx) * b_t) as f32,
                (fy + (ty - fy) * b_t) as f32,
                server_to_raw_z((fz + (tz - fz) * b_t) as f32),
            ];
            let mut visited = [u32::MAX; MAX_DROP_HOPS];
            let mut hops = 0usize;

            loop {
                let (reached, stop_raw, stop_poly) = region.walk_straight_end_with_stop_poly_raw(
                    cur_raw,
                    target_raw,
                    self.min_walk_clearance,
                );
                let moved_horiz = (stop_raw[0] - cur_raw[0]).hypot(stop_raw[1] - cur_raw[1]);
                if moved_horiz > 1e-3 && horiz_blocked(cur_raw, stop_raw) {
                    return GeoWalkResult {
                        reached: false,
                        end_pos: [
                            f64::from(cur_raw[0]),
                            f64::from(cur_raw[1]),
                            f64::from(raw_to_server_z(cur_raw[2])),
                        ],
                        drop_used,
                    };
                }
                if reached {
                    if horiz_blocked(cur_raw, stop_raw) {
                        return GeoWalkResult {
                            reached: false,
                            end_pos: [
                                f64::from(cur_raw[0]),
                                f64::from(cur_raw[1]),
                                f64::from(raw_to_server_z(cur_raw[2])),
                            ],
                            drop_used,
                        };
                    }
                    let stop_srv_z = raw_to_server_z(stop_raw[2]);
                    cur_z = stop_srv_z;
                    last_ok = [
                        f64::from(stop_raw[0]),
                        f64::from(stop_raw[1]),
                        f64::from(stop_srv_z),
                    ];
                    break;
                }

                // If the player stops right in front of a closed door/obelisk before the rim,
                // never bypass it via a drop link.
                if (target_raw[0] - stop_raw[0]).hypot(target_raw[1] - stop_raw[1]) > 1e-3
                    && dynamic_world.dynamic_barriers_block_segment(
                        f64::from(cur_raw[0]),
                        f64::from(cur_raw[1]),
                        f64::from(raw_to_server_z(cur_raw[2])),
                        f64::from(target_raw[0]),
                        f64::from(target_raw[1]),
                        f64::from(raw_to_server_z(target_raw[2])),
                        barriers,
                        false,
                    )
                    && region.drop_links().is_none()
                {
                    return GeoWalkResult {
                        reached: false,
                        end_pos: [
                            f64::from(stop_raw[0]),
                            f64::from(stop_raw[1]),
                            f64::from(raw_to_server_z(stop_raw[2])),
                        ],
                        drop_used,
                    };
                }

                let stop_srv = [
                    f64::from(stop_raw[0]),
                    f64::from(stop_raw[1]),
                    f64::from(raw_to_server_z(stop_raw[2])),
                ];
                let Some(drop_links) = region.drop_links() else {
                    return GeoWalkResult {
                        reached: false,
                        end_pos: stop_srv,
                        drop_used,
                    };
                };
                let Some(nm) = region.navmesh() else {
                    return GeoWalkResult {
                        reached: false,
                        end_pos: stop_srv,
                        drop_used,
                    };
                };
                if hops >= MAX_DROP_HOPS {
                    return GeoWalkResult {
                        reached: false,
                        end_pos: stop_srv,
                        drop_used,
                    };
                }
                let Some(last_pid) = stop_poly else {
                    return GeoWalkResult {
                        reached: false,
                        end_pos: stop_srv,
                        drop_used,
                    };
                };
                if visited[..hops].contains(&last_pid) {
                    return GeoWalkResult {
                        reached: false,
                        end_pos: stop_srv,
                        drop_used,
                    };
                }
                let dir_x = target_raw[0] - stop_raw[0];
                let dir_y = target_raw[1] - stop_raw[1];
                let dir_len = dir_x.hypot(dir_y);
                if !dir_len.is_finite() || dir_len < 1e-3 {
                    return GeoWalkResult {
                        reached: false,
                        end_pos: stop_srv,
                        drop_used,
                    };
                }
                let move_dir = [dir_x / dir_len, dir_y / dir_len];
                let edge_dist_max = f32::from(nm.cs).max(8.0) * 2.0;
                let max_step_dz =
                    f32::from(nm.max_climb).max(20.0) + f32::from(nm.cs).max(8.0);
                let detail = region.detail_mesh();

                let mut best: Option<(f32, f32, DropStepInfo, bool)> = None;
                for rec in drop_links.drops_from_poly(last_pid) {
                    if !is_player && (rec.flags & DROP_FLAG_BOT_ALLOWED) == 0 {
                        continue;
                    }
                    if visited[..hops].contains(&rec.to_poly) {
                        continue;
                    }
                    let Some((p0, p1, out_n)) = edge_endpoints_and_outward_normal_xy(
                        nm,
                        last_pid,
                        usize::from(rec.from_edge_idx),
                    ) else {
                        continue;
                    };
                    // Match `stop_raw` against the full source edge segment `(p0, p1)` so long
                    // subdivided edges (e.g. `entry_t_q16` at 0.25/0.75) still match mid-edge crossings.
                    let edge_dist = point_to_segment_dist_xy(
                        [stop_raw[0], stop_raw[1]],
                        [p0[0], p0[1]],
                        [p1[0], p1[1]],
                    );
                    if edge_dist > edge_dist_max {
                        continue;
                    }
                    if move_dir[0] * out_n[0] + move_dir[1] * out_n[1] <= DROP_DIR_DOT_MIN {
                        continue;
                    }
                    let Some((entry_raw, _)) = rec.entry_point_and_outward_normal(nm, detail)
                    else {
                        continue;
                    };
                    let land_raw = resolve_drop_land_pos_raw(rec, nm, detail);
                    // Only allow non-zero vertical descent on drops.
                    if land_raw[2] >= stop_raw[2] - 20.0 && !rec.kind.is_water() {
                        continue;
                    }
                    let max_brow_z = crest_aware_brow_z_raw(
                        region,
                        [stop_raw[0], stop_raw[1]],
                        entry_raw[2].max(stop_raw[2]),
                        out_n,
                    );
                    // Check dynamic barriers on BOTH arc segments (`stop -> apex -> land`).
                    // Never run Z-blind 2D `virtual_obstacles_block_segment` across vertical drops.
                    if !drop_arc_barriers_clear(
                        stop_raw,
                        land_raw,
                        max_brow_z,
                        dynamic_world,
                        barriers,
                    ) {
                        continue;
                    }
                    let mid_slope_snap = is_player
                        && is_mid_slope_click_for_drop(
                            rec,
                            nm,
                            detail,
                            stop_raw,
                            entry_raw,
                            land_raw,
                            target_raw,
                            max_step_dz,
                        );
                    let entry_dist =
                        (stop_raw[0] - entry_raw[0]).hypot(stop_raw[1] - entry_raw[1]);
                    let info = DropStepInfo {
                        from_poly: rec.from_poly,
                        to_poly: rec.to_poly,
                        kind: rec.kind,
                        drop_height_u: rec.drop_height_u,
                        water_depth_u: rec.water_depth_u,
                        land_pos_raw: land_raw,
                    };
                    let replace = match best {
                        None => true,
                        Some((best_edge, best_entry, _, best_mid)) => {
                            (mid_slope_snap && !best_mid)
                                || (mid_slope_snap == best_mid
                                    && (edge_dist < best_edge - 0.5
                                        || ((edge_dist - best_edge).abs() <= 0.5
                                            && entry_dist < best_entry)))
                        }
                    };
                    if replace {
                        best = Some((edge_dist, entry_dist, info, mid_slope_snap));
                    }
                }

                let Some((_, _, chosen, mid_slope_snap)) = best else {
                    return GeoWalkResult {
                        reached: false,
                        end_pos: stop_srv,
                        drop_used,
                    };
                };

                visited[hops] = last_pid;
                hops += 1;
                drop_used = Some(match drop_used {
                    Some(prev) if drop_severity(prev.kind) > drop_severity(chosen.kind) => prev,
                    _ => chosen,
                });

                let land_raw = chosen.land_pos_raw;
                let land_srv = [
                    f64::from(land_raw[0]),
                    f64::from(land_raw[1]),
                    f64::from(raw_to_server_z(land_raw[2])),
                ];
                if chosen.kind.is_water() {
                    let close_to_target = idx + 1 == crossed.len()
                        && (target_raw[0] - land_raw[0]).hypot(target_raw[1] - land_raw[1])
                            <= edge_dist_max;
                    return GeoWalkResult {
                        reached: close_to_target,
                        end_pos: land_srv,
                        drop_used,
                    };
                }
                if mid_slope_snap {
                    return GeoWalkResult {
                        reached: true,
                        end_pos: land_srv,
                        drop_used,
                    };
                }
                let rem_horiz =
                    (target_raw[0] - land_raw[0]).hypot(target_raw[1] - land_raw[1]);
                if rem_horiz <= f32::from(nm.cs).max(8.0) {
                    cur_z = raw_to_server_z(land_raw[2]);
                    last_ok = land_srv;
                    break;
                }
                cur_raw = land_raw;
            }

            // Bridge the `+-0.5u` tile-inset gap against `region`'s BVH so thin static
            // walls sitting right on a region border cannot be slipped through.
            if crossed.len() > 1 {
                let probe_h = (self.min_walk_clearance * 0.5).clamp(4.0, 24.0);
                let pad_t = (1.5 / seg_len).min(0.25);
                if idx + 1 < crossed.len() {
                    let s0 = (t1 - pad_t).max(0.0);
                    let s1 = (t1 + pad_t).min(1.0);
                    let a = [
                        (fx + (tx - fx) * s0) as f32,
                        (fy + (ty - fy) * s0) as f32,
                        (fz + (tz - fz) * s0) as f32 + probe_h,
                    ];
                    let b = [
                        (fx + (tx - fx) * s1) as f32,
                        (fy + (ty - fy) * s1) as f32,
                        (fz + (tz - fz) * s1) as f32 + probe_h,
                    ];
                    if region.raycast_server(a, b).is_some() {
                        return GeoWalkResult {
                            reached: false,
                            end_pos: last_ok,
                            drop_used,
                        };
                    }
                }
                if idx > 0 {
                    let s0 = (t0 - pad_t).max(0.0);
                    let s1 = (t0 + pad_t).min(1.0);
                    let a = [
                        (fx + (tx - fx) * s0) as f32,
                        (fy + (ty - fy) * s0) as f32,
                        (fz + (tz - fz) * s0) as f32 + probe_h,
                    ];
                    let b = [
                        (fx + (tx - fx) * s1) as f32,
                        (fy + (ty - fy) * s1) as f32,
                        (fz + (tz - fz) * s1) as f32 + probe_h,
                    ];
                    if region.raycast_server(a, b).is_some() {
                        return GeoWalkResult {
                            reached: false,
                            end_pos: last_ok,
                            drop_used,
                        };
                    }
                }
            }
        }

        GeoWalkResult {
            reached: true,
            end_pos: if drop_used.is_some() {
                last_ok
            } else {
                [tx, ty, tz]
            },
            drop_used,
        }
    }

    /// Validates a bounded coastal `NO_POLY` drop from `shelf_start` across `<= 48u`
    /// horizontal shelf into an `RWV1` water volume (`<= 160u` vertical drop) using
    /// crest-aware `sphere_cast(r=16)` and 3D `dynamic_barriers_block_segment` on both
    /// arc segments. Returns the cleared water-entry `(x, y)` in server coordinates.
    pub fn check_coastal_no_poly_drop(
        &self,
        shelf_start: (i32, i32, i32),
        edge_wet: (i32, i32),
        dst: (i32, i32),
        entry_sh_server: f64,
        dynamic_world: &GeodataWorld,
        barriers: DynamicBarriers<'_>,
    ) -> Option<(i32, i32)> {
        if !entry_sh_server.is_finite() {
            return None;
        }
        let srx = region_x_of(shelf_start.0);
        let sry = region_y_of(shelf_start.1);
        let region = self.get_region(srx, sry)?;
        let nm = region.navmesh()?;
        let detail = region.detail_mesh();

        let dx_edge = f64::from(edge_wet.0 - shelf_start.0);
        let dy_edge = f64::from(edge_wet.1 - shelf_start.1);
        let shelf_dist = dx_edge.hypot(dy_edge);
        if !shelf_dist.is_finite() || shelf_dist > f64::from(COASTAL_DROP_MAX_HORIZ_U) {
            return None;
        }
        let vert_drop = f64::from(shelf_start.2) - entry_sh_server;
        if !vert_drop.is_finite()
            || vert_drop < -1.0
            || vert_drop > f64::from(COASTAL_DROP_MAX_VERT_U)
        {
            return None;
        }

        let shelf_raw = [
            shelf_start.0 as f32,
            shelf_start.1 as f32,
            server_to_raw_z(shelf_start.2 as f32),
        ];
        let entry_sh_raw = server_to_raw_z(entry_sh_server as f32);
        let max_step_dz = f32::from(nm.max_climb).max(20.0) + f32::from(nm.cs).max(8.0);
        // Must genuinely involve an unmeshed `NO_POLY` coastal shelf (either at `shelf_start`
        // or the midpoint toward `edge_wet`).
        let mid_raw = [
            (shelf_start.0 + edge_wet.0) as f32 * 0.5,
            (shelf_start.1 + edge_wet.1) as f32 * 0.5,
            shelf_raw[2],
        ];
        let shelf_is_no_poly = nm
            .find_poly_containing_xy_near_z_with_detail(shelf_raw, max_step_dz, detail)
            .is_none()
            || nm
                .find_poly_containing_xy_near_z_with_detail(mid_raw, max_step_dz, detail)
                .is_none();
        if !shelf_is_no_poly {
            return None;
        }
        // Require a real upward-facing slab beneath `shelf_start`.
        if region
            .floor_z_raw(shelf_raw[0], shelf_raw[1], shelf_raw[2], 32.0)
            .is_none()
        {
            return None;
        }

        let dir_dst_x = f64::from(dst.0 - edge_wet.0);
        let dir_dst_y = f64::from(dst.1 - edge_wet.1);
        let rem_len = dir_dst_x.hypot(dir_dst_y);
        let (ux, uy) = if rem_len > 1e-3 {
            (dir_dst_x / rem_len, dir_dst_y / rem_len)
        } else if shelf_dist > 1e-3 {
            (dx_edge / shelf_dist, dy_edge / shelf_dist)
        } else {
            return None;
        };
        let dir_f = [ux as f32, uy as f32];
        let max_brow_z =
            crest_aware_brow_z_raw(region, [shelf_raw[0], shelf_raw[1]], shelf_raw[2], dir_f);

        for extra in [0.0f64, 16.0, 24.0] {
            let adv = extra.min(rem_len.max(0.0));
            let cx = edge_wet.0.saturating_add((ux * adv).round() as i32);
            let cy = edge_wet.1.saturating_add((uy * adv).round() as i32);
            let total_d = f64::from(cx - shelf_start.0).hypot(f64::from(cy - shelf_start.1));
            if total_d > f64::from(COASTAL_DROP_MAX_HORIZ_U) {
                continue;
            }
            let land_region = self.get_region(region_x_of(cx), region_y_of(cy))?;
            if dynamic_world.is_in_virtual_obstacle(cx, cy) {
                continue;
            }
            if land_region
                .water_volume_at_server(cx as f32, cy as f32, entry_sh_server as f32)
                .is_none()
            {
                continue;
            }
            let land_raw = [cx as f32, cy as f32, entry_sh_raw];
            let p_start = [shelf_raw[0], shelf_raw[1], max_brow_z + DROP_ARC_CLEARANCE_Z_U];
            let apex_z = max_brow_z.max(entry_sh_raw) + DROP_ARC_CLEARANCE_Z_U;
            let p_apex = [land_raw[0], land_raw[1], apex_z];
            let p_water = [land_raw[0], land_raw[1], entry_sh_raw + DROP_ARC_CLEARANCE_Z_U];
            if region
                .bvh()
                .sphere_cast(p_start, p_apex, DROP_SPHERE_RADIUS_U)
                .is_some()
                || land_region
                    .bvh()
                    .sphere_cast(p_apex, p_water, DROP_SPHERE_RADIUS_U)
                    .is_some()
            {
                continue;
            }
            if !drop_arc_barriers_clear(shelf_raw, land_raw, max_brow_z, dynamic_world, barriers) {
                continue;
            }
            return Some((cx, cy));
        }
        None
    }

    /// Computes the BVH ray height for floating/swimming checks: lifts feet Z by
    /// `probe_h` (clamped just below `surface_height`) when swimming so sloping
    /// seabed bumps do not graze a 0u-clearance ray while leaving `surface_height = None`
    /// raw 3D traces unchanged.
    #[inline]
    pub fn floating_ray_z(z: f32, surface_height: Option<f64>, probe_h: f32) -> f32 {
        match surface_height.filter(|sh| sh.is_finite()) {
            Some(sh) => (z + probe_h).min(sh as f32 - 0.5).max(z),
            None => z,
        }
    }

    /// Traces a swimming sub-segment against `region` BVH, fast-pathing clear rays
    /// and falling back to terrain-following `16u` steps ONLY when a ray hits an
    /// upward-facing sloping seabed (`normal[2] > 0.5`) under a finite `surface_height`.
    /// Vertical walls, cliffs, doors, steep slopes, and undersides (`normal[2] <= 0.5`) block strictly.
    pub fn trace_floating_region_server(
        region: &L2g2Region,
        p0: [f32; 3],
        p1: [f32; 3],
        surface_height: Option<f64>,
        probe_h: f32,
    ) -> Option<(i32, i32, i32)> {
        let ray_p0 = [p0[0], p0[1], Self::floating_ray_z(p0[2], surface_height, probe_h)];
        let ray_p1 = [p1[0], p1[1], Self::floating_ray_z(p1[2], surface_height, probe_h)];
        let hit = region.raycast_server(ray_p0, ray_p1)?;
        if let Some(sh) = surface_height.filter(|v| v.is_finite())
            && hit.normal[2] > 0.5
        {
            let sh_f = sh as f32 - 0.5;
            let dx = p1[0] - p0[0];
            let dy = p1[1] - p0[1];
            let dz = p1[2] - p0[2];
            let horiz = dx.hypot(dy);
            let steps = ((horiz / 16.0).ceil().max(1.0) as usize).min(MAX_FLOATING_STEPS);
            let step_horiz = (horiz / steps as f32).max(16.0);
            // Match UE2 `WalkableFloorZ = 0.70` (`tan(acos(0.70)) ~= 1.02`, `45.57 deg`)
            // so gentle seabed bumps pass while continuous `63.4 deg` cliff climbs stay blocked.
            const MAX_SWIM_SLOPE_TAN: f32 = 1.02;
            let mut prev = [p0[0], p0[1], Self::floating_ray_z(p0[2], surface_height, 1.0)];
            let mut prev_floor = p0[2];
            let mut prev_target_z = p0[2];
            let start_base = p0[2];
            let mut last_ok = (p0[0].round() as i32, p0[1].round() as i32, p0[2].round() as i32);
            let mut clear = true;
            for i in 1..=steps {
                let t = i as f32 / steps as f32;
                let nx = p0[0] + dx * t;
                let ny = p0[1] + dy * t;
                let target_z = (p0[2] + dz * t).min(sh_f);
                let floor_z = region
                    .floor_z_server(nx, ny, prev_floor.max(target_z), L2G2_FLOOR_PROBE_UP)
                    .map_or(target_z, |(fz, _)| fz);
                // Reject dry-shore climbs above the clamped water surface.
                if floor_z > sh_f {
                    clear = false;
                    break;
                }
                // Match `geodata_old` (`lib.rs:2142,2220`): keep step 1 pinned to
                // `start_base` so seabed starts cannot launder climb budget, cap
                // multi-step climb slope at `45.57 deg` (preventing continuous
                // `63.4 deg` cliff climbs), and on subsequent steps allow clearing
                // underwater ridges strictly below `prev_target_z`.
                let max_climb = crate::FLOATING_MAX_CLIMB as f32;
                let per_step_cap = if i == 1 {
                    max_climb
                } else {
                    max_climb.min(step_horiz * MAX_SWIM_SLOPE_TAN)
                };
                let below_pz = (i > 1).then_some(prev_target_z);
                if floor_z > prev_floor.max(start_base) + per_step_cap
                    && !below_pz.is_some_and(|ray_z| floor_z < ray_z)
                {
                    clear = false;
                    break;
                }
                let nz = target_z.max(floor_z + 1.0).min(sh_f);
                let cur = [nx, ny, nz];
                if let Some(step_hit) = region.raycast_server(prev, cur)
                    && step_hit.normal[2] <= 0.5
                {
                    clear = false;
                    break;
                }
                prev = cur;
                prev_floor = floor_z.min(sh_f);
                prev_target_z = target_z;
                last_ok = (nx.round() as i32, ny.round() as i32, nz.round() as i32);
            }
            if clear {
                return None;
            }
            return Some(last_ok);
        }
        let rd = [
            ray_p1[0] - ray_p0[0],
            ray_p1[1] - ray_p0[1],
            ray_p1[2] - ray_p0[2],
        ];
        let seg_len = (rd[0] * rd[0] + rd[1] * rd[1] + rd[2] * rd[2]).sqrt();
        let safe_frac = if seg_len > 1e-4 {
            ((hit.t - 16.0_f32.min(hit.t)).max(0.0) / seg_len).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let d = [p1[0] - p0[0], p1[1] - p0[1], p1[2] - p0[2]];
        Some((
            (p0[0] + d[0] * safe_frac).round() as i32,
            (p0[1] + d[1] * safe_frac).round() as i32,
            (p0[2] + d[2] * safe_frac).round() as i32,
        ))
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
        let raw_fz = f64::from(from.2);
        let fz = surface_height
            .filter(|sh| sh.is_finite())
            .map_or(raw_fz, |sh| raw_fz.min(sh));
        let tx = f64::from(to.0);
        let ty = f64::from(to.1);
        let raw_tz = f64::from(to.2);
        let tz = surface_height
            .filter(|sh| sh.is_finite())
            .map_or(raw_tz, |sh| raw_tz.min(sh));
        let clamped_from = (from.0, from.1, fz.round() as i32);
        let clamped_to = (to.0, to.1, tz.round() as i32);

        // 1. Dynamic barriers & virtual obstacles strictly precede static BVH queries.
        if dynamic_world.dynamic_barriers_block_segment(fx, fy, fz, tx, ty, tz, barriers, false)
            || dynamic_world.virtual_obstacles_block_segment(fx, fy, tx, ty)
        {
            return (false, clamped_from);
        }

        let total_len = ((tx - fx).powi(2) + (ty - fy).powi(2) + (tz - fz).powi(2)).sqrt();
        if !total_len.is_finite() || total_len <= 1e-3 {
            return (true, clamped_to);
        }

        let probe_h = (self.min_walk_clearance * 0.5).clamp(4.0, 23.0);
        let seg_len = (tx - fx).hypot(ty - fy).max(1.0);
        let pad_t = (1.5 / seg_len).min(0.25);
        let crossed = collect_crossed_regions(fx, fy, tx, ty);
        let mut last_ok = clamped_from;
        for (idx, &(rx, ry, t0, t1)) in crossed.iter().enumerate() {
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
                    p1[0].floor() as i32,
                    p1[1].floor() as i32,
                    p1[2].round() as i32,
                );
                continue;
            };
            if t1 > t0
                && let Some(stop) =
                    Self::trace_floating_region_server(region, p0, p1, surface_height, probe_h)
            {
                return (false, stop);
            }
            if crossed.len() > 1 {
                if idx + 1 < crossed.len() {
                    let s0 = (t1 - pad_t).max(0.0);
                    let s1 = (t1 + pad_t).min(1.0);
                    let a = [
                        (fx + (tx - fx) * s0) as f32,
                        (fy + (ty - fy) * s0) as f32,
                        Self::floating_ray_z((fz + (tz - fz) * s0) as f32, surface_height, probe_h),
                    ];
                    let b = [
                        (fx + (tx - fx) * s1) as f32,
                        (fy + (ty - fy) * s1) as f32,
                        Self::floating_ray_z((fz + (tz - fz) * s1) as f32, surface_height, probe_h),
                    ];
                    if let Some(hit) = region.raycast_server(a, b)
                        && hit.normal[2] <= 0.5
                    {
                        return (
                            false,
                            (p1[0].floor() as i32, p1[1].floor() as i32, p1[2].round() as i32),
                        );
                    }
                }
                if idx > 0 {
                    let s0 = (t0 - pad_t).max(0.0);
                    let s1 = (t0 + pad_t).min(1.0);
                    let a = [
                        (fx + (tx - fx) * s0) as f32,
                        (fy + (ty - fy) * s0) as f32,
                        Self::floating_ray_z((fz + (tz - fz) * s0) as f32, surface_height, probe_h),
                    ];
                    let b = [
                        (fx + (tx - fx) * s1) as f32,
                        (fy + (ty - fy) * s1) as f32,
                        Self::floating_ray_z((fz + (tz - fz) * s1) as f32, surface_height, probe_h),
                    ];
                    if let Some(hit) = region.raycast_server(a, b)
                        && hit.normal[2] <= 0.5
                    {
                        return (false, last_ok);
                    }
                }
            }
            last_ok = (
                p1[0].floor() as i32,
                p1[1].floor() as i32,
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
                DismountOutcome::Allow { z: az, tag } => {
                    if region
                        .water_volume_at_server(x as f32, y as f32, az)
                        .is_some()
                    {
                        // Never dismount onto a submerged seabed inside `RWV1`.
                    } else if (z as f32) > az + 4.0 {
                        // Raw air point: verify honest upward-facing BVH floor beneath `(x, y, z)`.
                        let max_drop = crate::wyvern::WYVERN_DISMOUNT_RAY_MAX_DROP_U
                            .max((z as f32 - az) + 16.0);
                        if let Some((ray_z, _normal)) =
                            self.ground_z_raycast_server(x, y, z, max_drop)
                            && (ray_z - az).abs() <= 4.0
                            && region
                                .water_volume_at_server(x as f32, y as f32, ray_z)
                                .is_none()
                        {
                            return DismountOutcome::Allow { z: ray_z, tag };
                        }
                        // Ray missed, hit an underside/wall, hit water, or disagreed with `az`:
                        // fall through to filtered candidate search below.
                    } else {
                        return DismountOutcome::Allow { z: az, tag };
                    }
                }
                DismountOutcome::Relocate {
                    x: rx_p,
                    y: ry_p,
                    z: rz_p,
                    ..
                } if dynamic_world
                    .is_in_virtual_obstacle(rx_p.round() as i32, ry_p.round() as i32)
                    || region.water_volume_at_server(rx_p, ry_p, rz_p).is_some() =>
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
        for (pid, pt_raw, tag, _score) in
            nm.collect_polys_in_radius_with_detail(pos_raw, search_radius, region.detail_mesh())
        {
            if !tag.is_safe_landing() {
                continue;
            }
            if enforce_component && !nm.is_in_safe_component(pid, MIN_RELOCATE_COMPONENT_POLYS) {
                continue;
            }
            if !region.has_headroom_at_navmesh_point_raw(pt_raw, min_clearance) {
                continue;
            }
            let srv_z = l2g2_core::raw_to_server_z(pt_raw[2]);
            if region
                .water_volume_at_server(pt_raw[0], pt_raw[1], srv_z)
                .is_some()
            {
                continue;
            }
            if dynamic_world.is_in_virtual_obstacle(pt_raw[0].round() as i32, pt_raw[1].round() as i32) {
                continue;
            }
            return DismountOutcome::Relocate {
                x: pt_raw[0],
                y: pt_raw[1],
                z: srv_z,
                tag,
            };
        }
        DismountOutcome::Deny
    }

    /// Server-frame pathfinding over `.l2g2` NavMesh with dynamic-barrier edge
    /// detouring and bounded multi-region stitching across `>= 3` loaded regions.
    pub fn find_path(
        &self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        max_nodes: u32,
        dynamic_world: &GeodataWorld,
        barriers: DynamicBarriers<'_>,
    ) -> Option<Vec<(i32, i32, i32)>> {
        self.find_path_with_goal(
            from,
            to,
            max_nodes,
            48.0,
            128.0,
            dynamic_world,
            barriers,
        )
    }

    /// Server-frame `.l2g2` pathfinding honoring caller `goal_radius` and
    /// `goal_z_tolerance` against the goal region's walkable `NavMesh`.
    #[allow(clippy::too_many_arguments)]
    pub fn find_path_with_goal(
        &self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        max_nodes: u32,
        goal_radius: f64,
        goal_z_tolerance: f64,
        dynamic_world: &GeodataWorld,
        barriers: DynamicBarriers<'_>,
    ) -> Option<Vec<(i32, i32, i32)>> {
        if max_nodes == 0 {
            return None;
        }
        let (fx, fy, _fz) = (f64::from(from.0), f64::from(from.1), f64::from(from.2));
        let (tx, ty, _tz) = (f64::from(to.0), f64::from(to.1), f64::from(to.2));
        let srx = region_x_of(from.0);
        let sry = region_y_of(from.1);
        let erx = region_x_of(to.0);
        let ery = region_y_of(to.1);
        let crossed = collect_crossed_regions(fx, fy, tx, ty);

        let edge_blocked = |a: [f32; 3], b: [f32; 3]| -> bool {
            dynamic_world.dynamic_barriers_block_segment(
                f64::from(a[0]),
                f64::from(a[1]),
                f64::from(a[2]),
                f64::from(b[0]),
                f64::from(b[1]),
                f64::from(b[2]),
                barriers,
                false,
            ) || dynamic_world.virtual_obstacles_block_segment(
                f64::from(a[0]),
                f64::from(a[1]),
                f64::from(b[0]),
                f64::from(b[1]),
            )
        };

        let validate_segments = |pts: &[(i32, i32, i32)]| -> bool {
            pts.windows(2).all(|w| {
                let (a, b) = (w[0], w[1]);
                !edge_blocked(
                    [a.0 as f32, a.1 as f32, a.2 as f32],
                    [b.0 as f32, b.1 as f32, b.2 as f32],
                )
            })
        };
        let all_waypoints_walkable = |pts: &[(i32, i32, i32)]| -> bool {
            pts.iter().skip(1).all(|&(wx, wy, wz)| {
                let rx = region_x_of(wx);
                let ry = region_y_of(wy);
                let Some(region) = self.get_region(rx, ry) else {
                    return true;
                };
                let Some(nm) = region.navmesh() else {
                    return true;
                };
                let raw = [wx as f32, wy as f32, l2g2_core::server_to_raw_z(wz as f32)];
                match nm.find_poly_containing_xy_near_z(raw, 64.0) {
                    Some(pid) => nm
                        .poly_info(pid)
                        .is_some_and(|info| info.surface_tag.is_walkable()),
                    None => true,
                }
            })
        };

        let from_s = [from.0 as f32, from.1 as f32, from.2 as f32];
        let to_s = [to.0 as f32, to.1 as f32, to.2 as f32];
        let goal_region = self.get_region(erx, ery)?;
        let goal_candidates =
            self.collect_goal_candidates(goal_region, to_s, goal_radius, goal_z_tolerance, dynamic_world);
        if goal_candidates.is_empty() {
            return None;
        }

        let mut remaining_nodes = max_nodes as usize;

        // 1. Single-region pathfinding with dynamic-barrier edge filtering so A*
        //    actually detours around closed doors/gates instead of failing post-hoc.
        if srx == erx && sry == ery {
            let region = self.get_region(srx, sry)?;
            let cand_total = goal_candidates.len();
            for (cand_idx, cand_to) in goal_candidates.into_iter().enumerate() {
                if remaining_nodes == 0 {
                    break;
                }
                let budget = if cand_idx + 1 == cand_total {
                    remaining_nodes
                } else {
                    remaining_nodes.div_ceil(2).max(1)
                };
                remaining_nodes = remaining_nodes.saturating_sub(budget);
                let Some(raw_pts) = region.find_path_with_edge_filter_server(
                    from_s,
                    cand_to,
                    self.min_walk_clearance,
                    budget,
                    |a, b| !edge_blocked(a, b),
                ) else {
                    continue;
                };
                let out: Vec<(i32, i32, i32)> = raw_pts
                    .into_iter()
                    .map(|p| (p[0].round() as i32, p[1].round() as i32, p[2].round() as i32))
                    .collect();
                if validate_segments(&out) && all_waypoints_walkable(&out) {
                    return Some(out);
                }
            }
            return None;
        }

        // Both endpoint regions must be loaded before any cross-region shortcut or stitch.
        let _start_region = self.get_region(srx, sry)?;

        // 2. Fast cross-region straight-walk only when EVERY crossed region is loaded.
        if crossed
            .iter()
            .all(|&(rx, ry, _, _)| self.get_region(rx, ry).is_some())
        {
            for &cand_to in &goal_candidates {
                let cand_i = (
                    cand_to[0].round() as i32,
                    cand_to[1].round() as i32,
                    cand_to[2].round() as i32,
                );
                if self.walk_straight_end(from, cand_i, dynamic_world, barriers).0 {
                    let out = vec![from, cand_i];
                    if validate_segments(&out) && all_waypoints_walkable(&out) {
                        return Some(out);
                    }
                }
            }
        }

        // 3. Bounded cardinal best-first search over loaded regions (`2..=MAX_MULTI_REGION_HOPS`).
        let chains = self.collect_region_chains((srx, sry), (erx, ery));
        let mut calls_left = MAX_MULTI_REGION_STITCH_CALLS;
        for chain in chains {
            for &cand_to in &goal_candidates {
                if calls_left == 0 || remaining_nodes == 0 {
                    return None;
                }
                let mut stitched: Vec<[f32; 3]> = Vec::new();
                if self.stitch_region_chain(
                    &chain,
                    0,
                    from_s,
                    cand_to,
                    &mut remaining_nodes,
                    &mut calls_left,
                    dynamic_world,
                    barriers,
                    &mut stitched,
                ) {
                    let mut out: Vec<(i32, i32, i32)> = stitched
                        .into_iter()
                        .map(|p| (p[0].round() as i32, p[1].round() as i32, p[2].round() as i32))
                        .collect();
                    out.dedup();
                    if validate_segments(&out) && all_waypoints_walkable(&out) {
                        return Some(out);
                    }
                }
            }
        }
        None
    }

    fn collect_goal_candidates(
        &self,
        region: &L2g2Region,
        to_s: [f32; 3],
        goal_radius: f64,
        goal_z_tolerance: f64,
        dynamic_world: &GeodataWorld,
    ) -> Vec<[f32; 3]> {
        let Some(nm) = region.navmesh() else {
            return Vec::new();
        };
        let eff_radius = if goal_radius.is_finite() && goal_radius > 0.0 {
            goal_radius.min(4096.0) as f32
        } else {
            0.0
        };
        let eff_z_tol = if goal_z_tolerance.is_finite() && goal_z_tolerance >= 0.0 {
            goal_z_tolerance as f32
        } else {
            f32::INFINITY
        };
        let to_raw = [to_s[0], to_s[1], l2g2_core::server_to_raw_z(to_s[2])];
        let z_ok = |raw_z: f32| -> bool {
            let sz = l2g2_core::raw_to_server_z(raw_z);
            (sz - to_s[2]).abs() <= eff_z_tol + 0.5
        };
        let xy_ok = |pt: [f32; 3]| -> bool {
            let dx = pt[0] - to_s[0];
            let dy = pt[1] - to_s[1];
            (dx * dx + dy * dy).sqrt() <= eff_radius.max(0.5)
        };

        let mut out: Vec<[f32; 3]> = Vec::with_capacity(8);
        let z_probe = if eff_z_tol.is_finite() {
            eff_z_tol.clamp(1.0, 256.0)
        } else {
            256.0
        };
        if let Some(pid) = nm.find_poly_containing_xy_near_z(to_raw, z_probe)
            && nm
                .poly_info(pid)
                .is_some_and(|info| info.surface_tag.is_walkable())
        {
            let poly_z = nm.poly_z_at_xy(pid, to_raw[0], to_raw[1]);
            if z_ok(poly_z) {
                let to_i = (to_s[0].round() as i32, to_s[1].round() as i32);
                if !dynamic_world.is_in_virtual_obstacle(to_i.0, to_i.1) {
                    out.push(to_s);
                }
            }
        }
        // Only fall back to searching nearby polygons when caller allows a positive radius.
        if eff_radius > 0.0 {
            let search_r = eff_radius.max(16.0);
            for (_pid, pt_raw, tag, _score) in
                nm.collect_polys_in_radius_with_detail(to_raw, search_r, region.detail_mesh())
            {
                if out.len() >= 8 {
                    break;
                }
                if !tag.is_walkable() || !z_ok(pt_raw[2]) {
                    continue;
                }
                let pt_s = [pt_raw[0], pt_raw[1], l2g2_core::raw_to_server_z(pt_raw[2])];
                if !xy_ok(pt_s) {
                    continue;
                }
                if dynamic_world
                    .is_in_virtual_obstacle(pt_s[0].round() as i32, pt_s[1].round() as i32)
                {
                    continue;
                }
                if out.iter().any(|p| {
                    let dx = p[0] - pt_s[0];
                    let dy = p[1] - pt_s[1];
                    let dz = p[2] - pt_s[2];
                    dx * dx + dy * dy + dz * dz < 16.0
                }) {
                    continue;
                }
                out.push(pt_s);
            }
        }
        out
    }

    /// Returns server-space border samples `(along, server_z)` for hybrid region stitching.
    pub fn border_samples_server(
        region: &L2g2Region,
        axis: u8,
        max_edge: bool,
        preferred_along: f32,
        limit: usize,
    ) -> Vec<(f32, f32)> {
        let Some(nm) = region.navmesh() else {
            return Vec::new();
        };
        nm.collect_border_polys(axis, max_edge, preferred_along, limit)
            .into_iter()
            .map(|(_pid, pt_raw, _tag)| {
                let along = if axis == 0 { pt_raw[1] } else { pt_raw[0] };
                (along, l2g2_core::raw_to_server_z(pt_raw[2]))
            })
            .collect()
    }

    fn collect_region_chains(
        &self,
        start: (i32, i32),
        goal: (i32, i32),
    ) -> Vec<Vec<(i32, i32)>> {
        use std::cmp::Reverse;
        use std::collections::BinaryHeap;

        let manhattan = |a: (i32, i32), b: (i32, i32)| -> usize {
            a.0.abs_diff(b.0) as usize + a.1.abs_diff(b.1) as usize
        };

        type RegionQueueItem = Reverse<(usize, usize, Vec<(i32, i32)>)>;
        let mut heap: BinaryHeap<RegionQueueItem> = BinaryHeap::new();
        let mut visit_counts: HashMap<(i32, i32), usize> = HashMap::new();
        let mut chains: Vec<Vec<(i32, i32)>> = Vec::new();
        let mut expanded = 0usize;

        heap.push(Reverse((manhattan(start, goal), 1, vec![start])));
        while let Some(Reverse((_f, _len, chain))) = heap.pop() {
            if expanded >= MAX_MULTI_REGION_EXPANDED || chains.len() >= MAX_REGION_CHAINS {
                break;
            }
            let cur = *chain.last().expect("non-empty chain");
            if cur == goal {
                chains.push(chain);
                continue;
            }
            let seen = visit_counts.entry(cur).or_insert(0);
            if *seen >= MAX_REGION_CHAINS {
                continue;
            }
            *seen += 1;
            expanded += 1;
            if chain.len() >= MAX_MULTI_REGION_HOPS {
                continue;
            }
            for (dx, dy) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                let nbr = (cur.0 + dx, cur.1 + dy);
                if self.get_region(nbr.0, nbr.1).is_none() || chain.contains(&nbr) {
                    continue;
                }
                let mut next_chain = chain.clone();
                next_chain.push(nbr);
                let g = next_chain.len();
                let h = manhattan(nbr, goal);
                if g + h <= MAX_MULTI_REGION_HOPS {
                    heap.push(Reverse((g + h, g, next_chain)));
                }
            }
        }
        chains
    }

    #[allow(clippy::too_many_arguments)]
    fn seam_portals_between(
        &self,
        k0: (i32, i32),
        r0: &L2g2Region,
        k1: (i32, i32),
        r1: &L2g2Region,
        preferred_from: [f32; 3],
        preferred_to: [f32; 3],
        dynamic_world: &GeodataWorld,
        barriers: DynamicBarriers<'_>,
    ) -> Vec<([f32; 3], [f32; 3])> {
        let axis: u8 = if k1.0 != k0.0 { 0 } else { 1 };
        let max_edge_0 = if axis == 0 { k1.0 > k0.0 } else { k1.1 > k0.1 };
        let max_edge_1 = !max_edge_0;
        let region_f = REGION_WORLD_SIZE as f32;
        let ox0 = ((k0.0 - crate::REGION_OFFSET_X) * REGION_WORLD_SIZE) as f32;
        let oy0 = ((k0.1 - crate::REGION_OFFSET_Y) * REGION_WORLD_SIZE) as f32;
        let ox1 = ((k1.0 - crate::REGION_OFFSET_X) * REGION_WORLD_SIZE) as f32;
        let oy1 = ((k1.1 - crate::REGION_OFFSET_Y) * REGION_WORLD_SIZE) as f32;

        let border_w = if axis == 0 {
            if max_edge_0 { ox0 + region_f } else { ox0 }
        } else if max_edge_0 {
            oy0 + region_f
        } else {
            oy0
        };
        let (min_along, max_along) = if axis == 0 {
            (oy0 + SEAM_INSET_UE2, oy0 + region_f - SEAM_INSET_UE2)
        } else {
            (ox0 + SEAM_INSET_UE2, ox0 + region_f - SEAM_INSET_UE2)
        };
        let (a_perp, b_perp, a_along, b_along) = if axis == 0 {
            (preferred_from[0], preferred_to[0], preferred_from[1], preferred_to[1])
        } else {
            (preferred_from[1], preferred_to[1], preferred_from[0], preferred_to[0])
        };
        let preferred_along = if (b_perp - a_perp).abs() > 1e-4 {
            let t = ((border_w - a_perp) / (b_perp - a_perp)).clamp(0.0, 1.0);
            (a_along + (b_along - a_along) * t).clamp(min_along, max_along)
        } else {
            ((a_along + b_along) * 0.5).clamp(min_along, max_along)
        };
        let hint_z = (preferred_from[2] + preferred_to[2]) * 0.5;

        let edge_blocked = |a: [f32; 3], b: [f32; 3]| -> bool {
            dynamic_world.dynamic_barriers_block_segment(
                f64::from(a[0]),
                f64::from(a[1]),
                f64::from(a[2]),
                f64::from(b[0]),
                f64::from(b[1]),
                f64::from(b[2]),
                barriers,
                false,
            ) || dynamic_world.virtual_obstacles_block_segment(
                f64::from(a[0]),
                f64::from(a[1]),
                f64::from(b[0]),
                f64::from(b[1]),
            )
        };

        let mut along_samples: Vec<(f32, f32)> = Vec::new();
        along_samples.push((preferred_along, hint_z));
        if let Some(nm0) = r0.navmesh() {
            for (_pid, pt_raw, _tag) in
                nm0.collect_border_polys(axis, max_edge_0, preferred_along, MAX_SEAM_PORTALS_PER_EDGE * 2)
            {
                let along = if axis == 0 { pt_raw[1] } else { pt_raw[0] };
                along_samples.push((
                    along.clamp(min_along, max_along),
                    l2g2_core::raw_to_server_z(pt_raw[2]),
                ));
            }
        }
        if let Some(nm1) = r1.navmesh() {
            for (_pid, pt_raw, _tag) in
                nm1.collect_border_polys(axis, max_edge_1, preferred_along, MAX_SEAM_PORTALS_PER_EDGE * 2)
            {
                let along = if axis == 0 { pt_raw[1] } else { pt_raw[0] };
                along_samples.push((
                    along.clamp(min_along, max_along),
                    l2g2_core::raw_to_server_z(pt_raw[2]),
                ));
            }
        }

        let mut portals: Vec<(f32, [f32; 3], [f32; 3])> = Vec::new();
        for (along, z_guess) in along_samples {
            if portals.iter().any(|(prev_a, _, _)| (along - *prev_a).abs() < 48.0) {
                continue;
            }
            let (p0_x, p0_y, p1_x, p1_y) = if axis == 0 {
                let x0 = if max_edge_0 {
                    ox0 + region_f - SEAM_INSET_UE2
                } else {
                    ox0 + SEAM_INSET_UE2
                };
                let x1 = if max_edge_0 {
                    ox1 + SEAM_INSET_UE2
                } else {
                    ox1 + region_f - SEAM_INSET_UE2
                };
                (x0, along, x1, along)
            } else {
                let y0 = if max_edge_0 {
                    oy0 + region_f - SEAM_INSET_UE2
                } else {
                    oy0 + SEAM_INSET_UE2
                };
                let y1 = if max_edge_0 {
                    oy1 + SEAM_INSET_UE2
                } else {
                    oy1 + region_f - SEAM_INSET_UE2
                };
                (along, y0, along, y1)
            };
            let Some((z0, tag0)) = r0.floor_z_server(p0_x, p0_y, z_guess, L2G2_FLOOR_PROBE_UP) else {
                continue;
            };
            if !tag0.is_walkable() {
                continue;
            }
            let Some((z1, tag1)) = r1.floor_z_server(p1_x, p1_y, z0, L2G2_FLOOR_PROBE_UP) else {
                continue;
            };
            if !tag1.is_walkable() || (z1 - z0).abs() > L2G2_FLOOR_PROBE_UP * 2.0 {
                continue;
            }
            let p0 = [p0_x, p0_y, z0];
            let p1 = [p1_x, p1_y, z1];
            if edge_blocked(p0, p1) {
                continue;
            }
            // Reject static border walls, thin seam lips, or unwalkable drops
            // across the `32u` crossing between `p0` and `p1`, using each side's
            // own floor height rather than a shared `z_mid`.
            let d = if max_edge_0 { 0.5_f32 } else { -0.5_f32 };
            let (edge0_x, edge0_y, edge1_x, edge1_y) = if axis == 0 {
                (border_w - d, along, border_w + d, along)
            } else {
                (along, border_w - d, along, border_w + d)
            };
            let edge0_z = r0
                .floor_z_server(edge0_x, edge0_y, z0, L2G2_FLOOR_PROBE_UP)
                .map_or(z0, |(z, _)| z);
            let edge1_z = r1
                .floor_z_server(edge1_x, edge1_y, z1, L2G2_FLOOR_PROBE_UP)
                .map_or(z1, |(z, _)| z);
            let edge0 = [edge0_x, edge0_y, edge0_z];
            let edge1 = [edge1_x, edge1_y, edge1_z];
            if !r0
                .walk_straight_end_server(p0, edge0, self.min_walk_clearance)
                .0
                || !r1
                    .walk_straight_end_server(edge1, p1, self.min_walk_clearance)
                    .0
            {
                continue;
            }
            let probe_h = (self.min_walk_clearance * 0.5).clamp(4.0, 24.0);
            let ray_a = [p0[0], p0[1], p0[2] + probe_h];
            let ray_b = [p1[0], p1[1], p1[2] + probe_h];
            if r0.raycast_server(ray_a, ray_b).is_some()
                || r1.raycast_server(ray_a, ray_b).is_some()
            {
                continue;
            }
            portals.push((along, p0, p1));
        }

        portals.sort_unstable_by(|a, b| {
            (a.0 - preferred_along)
                .abs()
                .total_cmp(&(b.0 - preferred_along).abs())
        });
        portals
            .into_iter()
            .take(MAX_SEAM_PORTALS_PER_EDGE)
            .map(|(_, p0, p1)| (p0, p1))
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn stitch_region_chain(
        &self,
        chain: &[(i32, i32)],
        idx: usize,
        cur_pt: [f32; 3],
        goal_pt: [f32; 3],
        remaining_nodes: &mut usize,
        calls_left: &mut usize,
        dynamic_world: &GeodataWorld,
        barriers: DynamicBarriers<'_>,
        out: &mut Vec<[f32; 3]>,
    ) -> bool {
        if *calls_left == 0 || *remaining_nodes == 0 {
            return false;
        }
        let k0 = chain[idx];
        let Some(r0) = self.get_region(k0.0, k0.1) else {
            return false;
        };
        let edge_blocked = |a: [f32; 3], b: [f32; 3]| -> bool {
            dynamic_world.dynamic_barriers_block_segment(
                f64::from(a[0]),
                f64::from(a[1]),
                f64::from(a[2]),
                f64::from(b[0]),
                f64::from(b[1]),
                f64::from(b[2]),
                barriers,
                false,
            ) || dynamic_world.virtual_obstacles_block_segment(
                f64::from(a[0]),
                f64::from(a[1]),
                f64::from(b[0]),
                f64::from(b[1]),
            )
        };
        let hops_left = (chain.len() - idx).max(1);
        if idx + 1 == chain.len() {
            *calls_left -= 1;
            let budget = *remaining_nodes;
            *remaining_nodes = 0;
            if let Some(seg) = r0.find_path_with_edge_filter_server(
                cur_pt,
                goal_pt,
                self.min_walk_clearance,
                budget,
                |a, b| !edge_blocked(a, b),
            ) {
                out.extend(seg);
                return true;
            }
            return false;
        }

        let k1 = chain[idx + 1];
        let Some(r1) = self.get_region(k1.0, k1.1) else {
            return false;
        };
        let portals =
            self.seam_portals_between(k0, r0, k1, r1, cur_pt, goal_pt, dynamic_world, barriers);
        let saved_len = out.len();
        for (p_a, p_b) in portals {
            if *calls_left == 0 || *remaining_nodes == 0 {
                break;
            }
            *calls_left -= 1;
            let budget = (*remaining_nodes / hops_left.saturating_add(1)).max(1);
            *remaining_nodes = remaining_nodes.saturating_sub(budget);
            let Some(seg) = r0.find_path_with_edge_filter_server(
                cur_pt,
                p_a,
                self.min_walk_clearance,
                budget,
                |a, b| !edge_blocked(a, b),
            ) else {
                continue;
            };
            out.extend(seg);
            if self.stitch_region_chain(
                chain,
                idx + 1,
                p_b,
                goal_pt,
                remaining_nodes,
                calls_left,
                dynamic_world,
                barriers,
                out,
            ) {
                return true;
            }
            out.truncate(saved_len);
        }
        false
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
    fn has_line_of_sight_with_eye_offsets(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        from_eye: f32,
        to_eye: f32,
        barriers: DynamicBarriers<'_>,
    ) -> bool {
        self.backend.has_line_of_sight_with_eye_offsets(
            from,
            to,
            from_eye,
            to_eye,
            self.dynamic_world,
            barriers,
        )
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
        goal_radius: f64,
        goal_z_tolerance: f64,
        barriers: DynamicBarriers<'_>,
    ) -> Option<Vec<(i32, i32, i32)>> {
        self.backend.find_path_with_goal(
            from,
            to,
            max_nodes,
            goal_radius,
            goal_z_tolerance,
            self.dynamic_world,
            barriers,
        )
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

    fn make_synthetic_bvh_region(
        rx: u8,
        ry: u8,
        origin_min: [f32; 3],
        aabb_max: [f32; 3],
        verts: Vec<[f32; 3]>,
        indices: Vec<[u32; 3]>,
        extra_sections: Vec<(u16, u16, Vec<u8>)>,
    ) -> Arc<L2g2Region> {
        let (scale, inv_scale) = BvhData::compute_region_scaling(origin_min, aabb_max);
        let raw_vertex_count = indices.len() * 3;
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
            raw_vertex_count,
        };
        let mut bvh_bytes = Vec::new();
        bvh.encode_payload(&mut bvh_bytes);
        let mut sections = vec![(SECTION_KIND_STATIC_LOS_BVH, SEC_FLAG_REQUIRED, bvh_bytes)];
        sections.extend(extra_sections);
        let bytes = encode_container(
            EncodeHeaderParams {
                schema_major: L2G2_SCHEMA_MAJOR,
                schema_minor: L2G2_SCHEMA_MINOR,
                rx,
                ry,
                z_frame: ZFrame::RawUe2,
                cs: 8,
                ch: 2,
                max_slope_deg_x100: 4557,
                min_clearance_u: 46,
                z_origin_raw: origin_min[2] as i32,
                z_span_raw: (aabb_max[2] - origin_min[2]).max(1.0) as u32,
            },
            &sections,
        );
        Arc::new(L2g2Region::from_bytes(&bytes).expect("decode synthetic l2g2"))
    }

    #[test]
    fn los_eye_offset_for_size_clamps_and_falls_back() {
        assert_eq!(los_eye_offset_for_size(0.0), L2G2_LOS_EYE_OFFSET);
        assert_eq!(los_eye_offset_for_size(-10.0), L2G2_LOS_EYE_OFFSET);
        assert_eq!(los_eye_offset_for_size(f64::NAN), L2G2_LOS_EYE_OFFSET);
        assert_eq!(los_eye_offset_for_size(f64::INFINITY), L2G2_LOS_EYE_OFFSET);
        assert_eq!(los_eye_offset_for_size(2.0), 8.0);
        assert_eq!(los_eye_offset_for_size(18.0), 36.0);
        assert_eq!(los_eye_offset_for_size(28.0), 56.0);
        assert_eq!(los_eye_offset_for_size(335.0), 200.0);
    }

    #[test]
    fn collect_crossed_regions_keeps_exact_border_endpoints_in_order() {
        let east = collect_crossed_regions(-65_537.0, 240_000.0, -65_536.0, 240_000.0);
        assert_eq!(east.first().map(|e| (e.0, e.1)), Some((17, 25)));
        assert_eq!(east.last().map(|e| (e.0, e.1)), Some((18, 25)));
        assert_eq!(east.len(), 2);

        let rev = collect_crossed_regions(-65_536.0, 240_000.0, -65_537.0, 240_000.0);
        assert_eq!(rev.first().map(|e| (e.0, e.1)), Some((18, 25)));
        assert_eq!(rev.last().map(|e| (e.0, e.1)), Some((17, 25)));
        assert_eq!(rev.len(), 2);

        let west = collect_crossed_regions(-98_304.0, 240_000.0, -98_305.0, 240_000.0);
        assert_eq!(west.first().map(|e| (e.0, e.1)), Some((17, 25)));
        assert_eq!(west.last().map(|e| (e.0, e.1)), Some((16, 25)));
        assert_eq!(west.len(), 2);
    }

    #[test]
    fn l2g2_has_line_of_sight_with_eye_offsets_and_same_cell_wall() {
        // Low fence at x=200 from z=0..40 raw (server z=26..66), plus a thin wall
        // inside the same 16u cell at x=104 (floor 0..200).
        let verts = vec![
            [0.0, 0.0, 0.0],
            [512.0, 0.0, 0.0],
            [512.0, 512.0, 0.0],
            [0.0, 512.0, 0.0],
            [200.0, 0.0, 0.0],
            [200.0, 512.0, 0.0],
            [200.0, 512.0, 40.0],
            [200.0, 0.0, 40.0],
            [104.0, 0.0, 0.0],
            [104.0, 512.0, 0.0],
            [104.0, 512.0, 200.0],
            [104.0, 0.0, 200.0],
        ];
        let indices = vec![
            [0, 1, 2],
            [0, 2, 3],
            [4, 5, 6],
            [4, 6, 7],
            [8, 9, 10],
            [8, 10, 11],
        ];
        let region = make_synthetic_bvh_region(
            20,
            18,
            [0.0, 0.0, -50.0],
            [512.0, 512.0, 250.0],
            verts,
            indices,
            Vec::new(),
        );
        let mut backend = L2g2Backend::new();
        backend.register_shared_region(20, 18, region);
        let world = GeodataWorld::new();
        let barriers = DynamicBarriers {
            garden_closed: false,
            siege_masks: &[],
            clan_hall_closed_mask: 0,
        };
        // Fence blocks Dwarf (36u) but clears Orc (56u) / default (48u).
        assert!(!backend.has_line_of_sight_with_eye_offsets(
            (150, 100, 26),
            (250, 100, 26),
            36.0,
            36.0,
            &world,
            barriers,
        ));
        assert!(backend.has_line_of_sight_with_eye_offsets(
            (150, 100, 26),
            (250, 100, 26),
            56.0,
            56.0,
            &world,
            barriers,
        ));
        // Thin wall inside one 16u cell (x=96..111) still blocks LOS.
        assert!(!backend.has_line_of_sight_with_eye_offsets(
            (98, 100, 26),
            (110, 100, 26),
            48.0,
            48.0,
            &world,
            barriers,
        ));
    }

    #[test]
    fn l2g2_stand_point_walkable_rejects_below_seabed_in_rwv1_water() {
        let mut rwv1 = Vec::new();
        rwv1.extend_from_slice(b"RWV1");
        rwv1.extend_from_slice(&[1u8, 20, 18, 0]);
        rwv1.extend_from_slice(&1u32.to_le_bytes());
        rwv1.extend_from_slice(&0u32.to_le_bytes());
        for v in [0.0f32, 0.0, -500.0, 512.0, 512.0, 200.0] {
            rwv1.extend_from_slice(&v.to_le_bytes());
        }
        rwv1.extend_from_slice(&[0u8, 0, 0, 0]);
        rwv1.extend_from_slice(&200.0f32.to_le_bytes());
        rwv1.extend_from_slice(&0.0f32.to_le_bytes());
        rwv1.extend_from_slice(&0.0f32.to_le_bytes());
        rwv1.extend_from_slice(&4u32.to_le_bytes());
        for [px, py] in [[0.0f32, 0.0], [512.0, 0.0], [512.0, 512.0], [0.0, 512.0]] {
            rwv1.extend_from_slice(&px.to_le_bytes());
            rwv1.extend_from_slice(&py.to_le_bytes());
        }
        // Seabed slab at raw z = 0 (server z = 26).
        let verts = vec![
            [0.0, 0.0, 0.0],
            [512.0, 0.0, 0.0],
            [512.0, 512.0, 0.0],
            [0.0, 512.0, 0.0],
        ];
        let indices = vec![[0, 1, 2], [0, 2, 3]];
        let region = make_synthetic_bvh_region(
            20,
            18,
            [0.0, 0.0, -500.0],
            [512.0, 512.0, 250.0],
            verts,
            indices,
            vec![(0x0004, 0, rwv1)],
        );
        let mut backend = L2g2Backend::new();
        backend.register_shared_region(20, 18, region);
        let world = GeodataWorld::new();
        assert_eq!(
            backend.stand_point_walkable(256, 256, 100, u32::MAX, &world),
            Some(true),
            "swimming above seabed inside RWV1 must remain allowed"
        );
        assert_eq!(
            backend.stand_point_walkable(256, 256, 6, u32::MAX, &world),
            Some(false),
            "point strictly below seabed inside RWV1 must be rejected"
        );
    }

    #[test]
    fn l2g2_trace_floating_rejects_dry_shore_climb_above_surface() {
        // Gentle ramp from raw z=0 at x=0 to raw z=100 at x=512 (server z=26..126).
        let verts = vec![
            [0.0, 0.0, 0.0],
            [512.0, 0.0, 100.0],
            [512.0, 512.0, 100.0],
            [0.0, 512.0, 0.0],
        ];
        let indices = vec![[0, 1, 2], [0, 2, 3]];
        let region = make_synthetic_bvh_region(
            20,
            18,
            [0.0, 0.0, -50.0],
            [512.0, 512.0, 150.0],
            verts,
            indices,
            Vec::new(),
        );
        // Swim at server z=40 under surface_height=50 toward x=450 where floor is ~114 (> 50).
        let stop = L2g2Backend::trace_floating_region_server(
            &region,
            [32.0, 256.0, 40.0],
            [450.0, 256.0, 40.0],
            Some(50.0),
            12.0,
        );
        assert!(stop.is_some(), "dry-shore climb above water surface must stop");
        let s = stop.unwrap();
        assert!(s.2 <= 50, "last_ok Z must stay at or below surface, got {s:?}");
    }

    fn make_drop_test_region(
        with_rdo1: bool,
        bot_allowed: bool,
        include_coastal_shelf: bool,
    ) -> Arc<L2g2Region> {
        use l2g2_core::{
            DROP_FLAG_BOT_ALLOWED, DropKind, DropLinksData, DropRecord, NO_POLY_NEIGHBOR,
            NavMeshData, NavVertex, PolyMeta, SECTION_KIND_DROP_LINKS, SECTION_KIND_NAVMESH,
            SECTION_KIND_WATER_VOLUMES, WaterKind, WaterVolumeRecord, WaterVolumeShape,
            WaterVolumesData, crc32,
        };
        let cs = 8u8;
        // Region (20, 18) starts at (0, 0).
        // poly 0: high plateau x=[16..96], y=[16..96], raw z=0 (srv 26)
        // poly 1: lower plateau x=[240..320], y=[16..96], raw z=-270 (srv -244)
        //   (NO_POLY gap x=[96..240] = 144u, drop=270u -> SlopeSlide)
        // poly 2: deep dry cliff bottom x=[448..528], y=[16..96], raw z=-610 (srv -584)
        //   (from poly 1 x=320 to poly 2 x=448 = 128u, drop=340u -> DamagingDrop)
        let vertices = vec![
            // poly 0 (0..4)
            NavVertex { x_cell: 2, y_cell: 2, z: 0 },
            NavVertex { x_cell: 12, y_cell: 2, z: 0 },
            NavVertex { x_cell: 12, y_cell: 12, z: 0 },
            NavVertex { x_cell: 2, y_cell: 12, z: 0 },
            // poly 1 (4..8)
            NavVertex { x_cell: 30, y_cell: 2, z: -270 },
            NavVertex { x_cell: 40, y_cell: 2, z: -270 },
            NavVertex { x_cell: 40, y_cell: 12, z: -270 },
            NavVertex { x_cell: 30, y_cell: 12, z: -270 },
            // poly 2 (8..12)
            NavVertex { x_cell: 56, y_cell: 2, z: -610 },
            NavVertex { x_cell: 66, y_cell: 2, z: -610 },
            NavVertex { x_cell: 66, y_cell: 12, z: -610 },
            NavVertex { x_cell: 56, y_cell: 12, z: -610 },
        ];
        let nm = NavMeshData {
            rx: 20,
            ry: 18,
            cs,
            ch: 2,
            flags: 0,
            max_climb: 20,
            min_clearance: 46,
            spatial_grid_side: 1,
            vertices,
            poly_vert_offsets: vec![0, 4, 8, 12],
            poly_verts: vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
            poly_neighbors: vec![NO_POLY_NEIGHBOR; 12],
            poly_meta: vec![
                PolyMeta { surface_tag: SurfaceTag::Walkable.as_u8(), flags: 0, band_id: 0 };
                3
            ],
            portals: Vec::new(),
            spatial_offsets: vec![0, 3],
            spatial_polys: vec![0, 1, 2],
            band_count: 1,
            max_layers_observed: 1,
            max_raw_layers_in_section: 1,
            layers_dropped: 0,
            neighbor_links: 0,
            vertical_portals: 0,
            seam_portals: 0,
        };
        let mut nm_bytes = Vec::new();
        nm.encode_payload(&mut nm_bytes);
        let nm_crc = crc32(&nm_bytes);
        let mut extra = vec![(SECTION_KIND_NAVMESH, 0, nm_bytes)];

        if with_rdo1 {
            let flags = if bot_allowed { DROP_FLAG_BOT_ALLOWED } else { 0 };
            let recs = vec![
                // poly 0 e[1] (x=96, y=16..96) -> poly 1 (x=240, y=56, z=-270) SlopeSlide (144u)
                DropRecord {
                    from_poly: 0,
                    to_poly: 1,
                    from_edge_idx: 1,
                    kind: DropKind::SlopeSlide,
                    flags,
                    entry_t_q16: 16_384,
                    drop_height_u: 270,
                    land_x_cell: 30,
                    land_y_cell: 7,
                    land_z_raw: -270,
                    water_depth_u: 0,
                },
                // poly 1 e[1] (x=320, y=16..96) -> poly 2 (x=448, y=56, z=-610) DamagingDrop (128u)
                DropRecord {
                    from_poly: 1,
                    to_poly: 2,
                    from_edge_idx: 1,
                    kind: DropKind::DamagingDrop,
                    flags,
                    entry_t_q16: 32_768,
                    drop_height_u: 340,
                    land_x_cell: 56,
                    land_y_cell: 7,
                    land_z_raw: -610,
                    water_depth_u: 0,
                },
            ];
            let drops = DropLinksData::new(3, nm_crc, recs).expect("valid synthetic RDO1");
            let mut rdo_bytes = Vec::new();
            drops.encode_payload(&mut rdo_bytes);
            extra.push((SECTION_KIND_DROP_LINKS, 0, rdo_bytes));
        }

        let mut verts = vec![
            // poly 0 floor
            [16.0, 16.0, 0.0],
            [96.0, 16.0, 0.0],
            [96.0, 96.0, 0.0],
            [16.0, 96.0, 0.0],
            // poly 1 floor
            [240.0, 16.0, -270.0],
            [320.0, 16.0, -270.0],
            [320.0, 96.0, -270.0],
            [240.0, 96.0, -270.0],
            // poly 2 floor
            [448.0, 16.0, -610.0],
            [528.0, 16.0, -610.0],
            [528.0, 96.0, -610.0],
            [448.0, 96.0, -610.0],
        ];
        let mut indices = vec![
            [0, 1, 2],
            [0, 2, 3],
            [4, 5, 6],
            [4, 6, 7],
            [8, 9, 10],
            [8, 10, 11],
        ];

        if include_coastal_shelf {
            // Coastal NO_POLY slab at x=[16..48], y=[300..360], raw z=-100 (srv -74),
            // RWV1 water covering y=[360..512], z=[-400..-134] (surface raw -134 -> srv -108).
            let b = verts.len() as u32;
            verts.extend_from_slice(&[
                [16.0, 300.0, -100.0],
                [80.0, 300.0, -100.0],
                [80.0, 360.0, -100.0],
                [16.0, 360.0, -100.0],
            ]);
            indices.push([b, b + 1, b + 2]);
            indices.push([b, b + 2, b + 3]);
            // Water seabed at raw z=-210 (depth=76u > 48u).
            let sb = verts.len() as u32;
            verts.extend_from_slice(&[
                [0.0, 360.0, -210.0],
                [128.0, 360.0, -210.0],
                [128.0, 512.0, -210.0],
                [0.0, 512.0, -210.0],
            ]);
            indices.push([sb, sb + 1, sb + 2]);
            indices.push([sb, sb + 2, sb + 3]);

            let wv = WaterVolumesData {
                rx: 20,
                ry: 18,
                flags: 0,
                volumes: vec![WaterVolumeRecord {
                    min: [0.0, 360.0, -400.0],
                    max: [128.0, 512.0, -134.0],
                    kind: WaterKind::Sea,
                    shape: WaterVolumeShape::ConvexPrism {
                        z_ref: -134.0,
                        slope_x: 0.0,
                        slope_y: 0.0,
                        verts_xy: vec![[0.0, 360.0], [128.0, 360.0], [128.0, 512.0], [0.0, 512.0]],
                    },
                }],
            };
            let mut wv_bytes = Vec::new();
            wv.encode_payload(&mut wv_bytes);
            extra.push((SECTION_KIND_WATER_VOLUMES, 0, wv_bytes));
        }

        make_synthetic_bvh_region(
            20,
            18,
            [0.0, 0.0, -700.0],
            [600.0, 520.0, 200.0],
            verts,
            indices,
            extra,
        )
    }

    #[test]
    fn rdo1_drops_player_mid_slope_asymmetry_door_and_bot_isolation() {
        let region = make_drop_test_region(true, false, true);
        let mut backend = L2g2Backend::new();
        backend.register_shared_region(20, 18, Arc::clone(&region));
        let mut world = GeodataWorld::new();
        let open = DynamicBarriers {
            garden_closed: false,
            siege_masks: &[],
            clan_hall_closed_mask: 0,
        };

        // Player walks poly 0 -> poly 1 across edge (x=96) far from entry_t_q16=0.25 (y=36) at y=84.
        let down = backend.walk_straight_end_with_drops(
            (40, 84, 26),
            (280, 84, -244),
            true,
            true,
            &world,
            open,
        );
        assert!(down.reached, "player must traverse SlopeSlide edge segment");
        assert_eq!(down.drop_used.map(|d| (d.from_poly, d.to_poly, d.kind)), Some((0, 1, DropKind::SlopeSlide)));

        // Mid-slope NO_POLY click (x=140, y=84, srv z=-35) snaps down to poly 1 landing.
        let mid = backend.walk_straight_end_with_drops(
            (40, 84, 26),
            (140, 84, -35),
            true,
            true,
            &world,
            open,
        );
        assert!(mid.reached, "player mid-slope NO_POLY click must snap down to poly 1");
        assert_eq!(mid.drop_used.map(|d| d.to_poly), Some(1));
        assert!(mid.end_pos[0] >= 239.0 && mid.end_pos[2] <= -243.0);

        // Reverse upward moves (poly 1 -> poly 0 and mid-slope -> poly 0) strictly blocked.
        let up = backend.walk_straight_end_with_drops(
            (280, 84, -244),
            (40, 84, 26),
            true,
            true,
            &world,
            open,
        );
        assert!(!up.reached && up.drop_used.is_none());

        // DamagingDrop poly 1 -> poly 2 (>333u).
        let dmg = backend.walk_straight_end_with_drops(
            (280, 56, -244),
            (480, 56, -584),
            true,
            true,
            &world,
            open,
        );
        assert!(dmg.reached);
        assert_eq!(dmg.drop_used.map(|d| d.kind), Some(DropKind::DamagingDrop));

        // Bot/NPC isolation: allow_drops=false AND (!is_player with bot_allowed=0) both refuse drop.
        assert!(
            !backend.walk_straight_end((40, 84, 26), (280, 84, -244), &world, open).0,
            "default walk_straight_end (allow_drops=false) must never drop"
        );
        let bot_no_flag = backend.walk_straight_end_with_drops(
            (40, 84, 26),
            (280, 84, -244),
            true,
            false,
            &world,
            open,
        );
        assert!(!bot_no_flag.reached && bot_no_flag.drop_used.is_none());

        // Opt-in bot_allowed=1 allows !is_player.
        let mut bot_backend = L2g2Backend::new();
        bot_backend.register_shared_region(20, 18, make_drop_test_region(true, true, false));
        let bot_ok = bot_backend.walk_straight_end_with_drops(
            (40, 84, 26),
            (280, 84, -244),
            true,
            false,
            &world,
            open,
        );
        assert!(bot_ok.reached && bot_ok.drop_used.is_some());

        // Closed dynamic door across the drop arc blocks traversal.
        world
            .set_garden_of_eva_doors(vec![[160.0, 0.0, -400.0, 160.0, 120.0, 100.0]])
            .unwrap();
        let closed = DynamicBarriers {
            garden_closed: true,
            siege_masks: &[],
            clan_hall_closed_mask: 0,
        };
        let blocked_door = backend.walk_straight_end_with_drops(
            (40, 84, 26),
            (280, 84, -244),
            true,
            true,
            &world,
            closed,
        );
        assert!(!blocked_door.reached && blocked_door.drop_used.is_none());

        // Coastal NO_POLY drop: clear inside <=48u / <=160u; blocked by closed door and >48u shelf.
        let cleared = backend.check_coastal_no_poly_drop(
            (48, 350, -74),
            (48, 362),
            (48, 450),
            -108.0,
            &world,
            open,
        );
        assert!(cleared.is_some(), "coastal NO_POLY drop <=48u/<=160u must clear");
        assert!(
            backend
                .check_coastal_no_poly_drop(
                    (48, 300, -74),
                    (48, 362),
                    (48, 450),
                    -108.0,
                    &world,
                    open,
                )
                .is_none(),
            "coastal shelf >48u must be rejected"
        );
        assert!(
            backend
                .check_coastal_no_poly_drop(
                    (48, 350, 80),
                    (48, 362),
                    (48, 450),
                    -108.0,
                    &world,
                    open,
                )
                .is_none(),
            "coastal vertical drop >160u must be rejected"
        );
        world
            .set_garden_of_eva_doors(vec![[0.0, 358.0, -200.0, 128.0, 358.0, 50.0]])
            .unwrap();
        assert!(
            backend
                .check_coastal_no_poly_drop(
                    (48, 350, -74),
                    (48, 362),
                    (48, 450),
                    -108.0,
                    &world,
                    closed,
                )
                .is_none(),
            "closed dynamic door must block coastal NO_POLY drop"
        );
    }
}
