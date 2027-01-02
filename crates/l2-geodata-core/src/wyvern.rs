//! 3D Wyvern flight collision using `l2g2_core::BvhData::sphere_cast`,
//! zero-allocation `PM_SlideMove` (`backoff = 1.0`, no overclip), 3D dynamic
//! barrier checks, `RWV1` water-skim clamping, honest `RNM1` sky-occlusion /
//! ceiling checks, and downward ground-Z raycasting.
//!
//! 2D `GeodataWorld::virtual_obstacles_block_segment` checks lack Z bounds and
//! are intentionally NOT applied to airborne 3D wyvern flight so ground-level
//! obelisk footprints do not project invisible infinite-height walls into the sky.

use l2g2_core::{SphereHit, raw_to_server_z, server_to_raw_z};

use crate::{DynamicBarriers, GeodataWorld, L2g2Backend, collect_crossed_regions, region_x_of, region_y_of};

/// Default Wyvern collision sphere radius (UE2 units).
pub const WYVERN_CAPSULE_RADIUS_U: f32 = 30.0;
/// Fractional skin offset (`skin = WYVERN_SLIDE_SKIN_FRAC * radius`) kept clear of hit planes.
pub const WYVERN_SLIDE_SKIN_FRAC: f32 = 0.1;
/// Exact orthogonal velocity-clipping backoff (strictly `1.0`, zero overclip).
pub const WYVERN_SLIDE_BACKOFF: f32 = 1.0;
/// Maximum slide-move collision bumps per step.
pub const WYVERN_SLIDE_MAX_BUMPS: usize = 4;
/// Minimum clearance (UE2 units) above `RWV1` water surfaces during wyvern flight.
pub const WYVERN_WATER_SKIM_CLEARANCE_U: f32 = 8.0;
/// Minimum overhead clearance (UE2 units) required to mount or fly under a ceiling.
pub const WYVERN_MIN_FLY_CEILING_U: f32 = 160.0;
/// Default maximum downward raycast distance (UE2 units) for wyvern dismount ground checks.
pub const WYVERN_DISMOUNT_RAY_MAX_DROP_U: f32 = 8192.0;

/// Maximum vertical offset (UE2 units) when matching a floor poly for `RNM1` sky occlusion.
const SKY_OCCLUDED_FLOOR_TOL_U: f32 = 128.0;
/// Water-skim sampling interval (UE2 units) along a flight sub-segment.
const WATER_SKIM_SAMPLE_STEP_U: f32 = 64.0;
/// Maximum water-skim samples per slide iteration (stack-only loop guard).
const WATER_SKIM_MAX_SAMPLES: usize = 16;

/// Reason a wyvern flight step or takeoff check was denied.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WyvernDenyReason {
    MissingRegion,
    SkyOccluded,
    NoFlyZone,
    DynamicBarrier,
    WaterSubmerged,
    InvalidInput,
}

/// Outcome of a bounded 3D `PM_SlideMove` wyvern flight step in server standing space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WyvernFlightResult {
    pub end: [f32; 3],
    pub blocked: bool,
    pub bumped_planes: u8,
    pub hit_water_skim: bool,
    pub denied_reason: Option<WyvernDenyReason>,
}

/// Normalized sweep hit consumed by [`pm_slide_move`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SlideTraceHit {
    pub t: f32,
    pub normal: [f32; 3],
    pub initial_overlap: bool,
    pub is_water_skim: bool,
}

#[inline]
fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
fn sub3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn add3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

#[inline]
fn mul3(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

#[inline]
fn cross3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[inline]
fn len3(v: [f32; 3]) -> f32 {
    dot3(v, v).sqrt()
}

#[inline]
fn normalize3(v: [f32; 3]) -> Option<[f32; 3]> {
    let l = len3(v);
    if !l.is_finite() || l <= 1e-6 {
        None
    } else {
        Some(mul3(v, l.recip()))
    }
}

#[inline]
fn is_finite3(v: [f32; 3]) -> bool {
    v[0].is_finite() && v[1].is_finite() && v[2].is_finite()
}

/// Projects `vel` orthogonally onto `normal` when moving into the plane
/// (`dot(vel, normal) < 0.0`). Callers pass [`WYVERN_SLIDE_BACKOFF`] (`1.0`).
#[inline]
pub fn clip_velocity(vel: [f32; 3], normal: [f32; 3], backoff: f32) -> [f32; 3] {
    let dot = dot3(vel, normal);
    if dot >= 0.0 {
        return vel;
    }
    let scale = dot * backoff;
    [
        vel[0] - normal[0] * scale,
        vel[1] - normal[1] * scale,
        vel[2] - normal[2] * scale,
    ]
}

/// Zero-allocation `PM_SlideMove` solver with exact `backoff = 1.0`,
/// `skin = WYVERN_SLIDE_SKIN_FRAC * radius`, 1-plane clip, 2-plane cross crease,
/// 3-plane wedge stop, duplicate-plane stop, reverse-velocity guard, and
/// initial-overlap protection.
pub fn pm_slide_move<F>(
    start: [f32; 3],
    end: [f32; 3],
    radius: f32,
    mut trace: F,
) -> WyvernFlightResult
where
    F: FnMut([f32; 3], [f32; 3]) -> Option<SlideTraceHit>,
{
    if !is_finite3(start) || !is_finite3(end) || !radius.is_finite() || radius < 0.0 {
        return WyvernFlightResult {
            end: if is_finite3(start) { start } else { [0.0; 3] },
            blocked: true,
            bumped_planes: 0,
            hit_water_skim: false,
            denied_reason: Some(WyvernDenyReason::InvalidInput),
        };
    }

    let orig_vel = sub3(end, start);
    if dot3(orig_vel, orig_vel) <= 1e-10 {
        return WyvernFlightResult {
            end: start,
            blocked: false,
            bumped_planes: 0,
            hit_water_skim: false,
            denied_reason: None,
        };
    }

    let skin = (WYVERN_SLIDE_SKIN_FRAC * radius).max(0.0);
    let mut planes = [[0.0f32; 3]; WYVERN_SLIDE_MAX_BUMPS + 1];
    let mut num_planes = 0usize;
    let mut pos = start;
    let mut vel = orig_vel;
    let mut blocked = false;
    let mut hit_water_skim = false;
    let mut bumped_planes = 0u8;

    for _bump in 0..WYVERN_SLIDE_MAX_BUMPS {
        let vel_len = len3(vel);
        if !vel_len.is_finite() || vel_len <= 1e-4 {
            break;
        }
        let target = add3(pos, vel);
        let Some(hit) = trace(pos, target) else {
            pos = target;
            break;
        };
        blocked = true;
        if hit.is_water_skim {
            hit_water_skim = true;
        }
        let Some(n) = normalize3(hit.normal) else {
            break;
        };

        if !hit.initial_overlap && hit.t > 0.0 {
            let clamped_t = hit.t.clamp(0.0, 1.0);
            let abs_vn = dot3(vel, n).abs();
            let back_t = if skin <= 0.0 {
                0.0
            } else if abs_vn > 1e-4 {
                (skin / abs_vn).min(clamped_t)
            } else {
                (skin / vel_len).min(clamped_t)
            };
            let move_t = (clamped_t - back_t).max(0.0);
            pos = [
                pos[0] + vel[0] * move_t,
                pos[1] + vel[1] * move_t,
                pos[2] + vel[2] * move_t,
            ];
            let rem = (1.0 - move_t).clamp(0.0, 1.0);
            vel = mul3(vel, rem);
        }

        // Duplicate plane: stop cleanly rather than looping or pushing artificially.
        if planes[..num_planes].iter().any(|p| dot3(*p, n) > 0.99) {
            break;
        }
        if num_planes >= planes.len() {
            break;
        }
        planes[num_planes] = n;
        num_planes += 1;
        bumped_planes = num_planes as u8;

        let mut clipped = vel;
        let mut valid_clip = false;
        for i in 0..num_planes {
            if dot3(vel, planes[i]) >= 0.0 {
                continue;
            }
            let mut try_vel = clip_velocity(vel, planes[i], WYVERN_SLIDE_BACKOFF);
            let mut ok = true;
            for j in 0..num_planes {
                if j == i {
                    continue;
                }
                if dot3(try_vel, planes[j]) < -1e-5 {
                    let Some(dir) = normalize3(cross3(planes[i], planes[j])) else {
                        try_vel = [0.0; 3];
                        ok = false;
                        break;
                    };
                    let d = dot3(dir, vel);
                    try_vel = mul3(dir, d);
                    for (k, pk) in planes[..num_planes].iter().enumerate() {
                        if k == i || k == j {
                            continue;
                        }
                        if dot3(try_vel, *pk) < -1e-5 {
                            return WyvernFlightResult {
                                end: pos,
                                blocked: true,
                                bumped_planes,
                                hit_water_skim,
                                denied_reason: None,
                            };
                        }
                    }
                    ok = true;
                    break;
                }
            }
            if ok {
                clipped = try_vel;
                valid_clip = true;
                break;
            }
        }
        if !valid_clip {
            break;
        }
        vel = clipped;
        if dot3(vel, orig_vel) <= 0.0 {
            break;
        }
    }

    WyvernFlightResult {
        end: pos,
        blocked,
        bumped_planes,
        hit_water_skim,
        denied_reason: None,
    }
}

#[inline]
fn is_better_hit(cur: Option<SlideTraceHit>, cand: SlideTraceHit) -> bool {
    match cur {
        None => true,
        Some(best) => {
            if cand.initial_overlap && !best.initial_overlap {
                true
            } else if !cand.initial_overlap && best.initial_overlap {
                false
            } else {
                cand.t < best.t
            }
        }
    }
}

impl L2g2Backend {
    /// Swept-sphere cast in server standing coordinates across crossed regions'
    /// `STATIC_LOS_BVH`, checking 3D Z-aware `dynamic_barriers_block_segment` and
    /// failing closed on missing regions when `fail_closed_missing_regions()` is set.
    ///
    /// 2D `virtual_obstacles_block_segment` (no Z bounds) is intentionally not applied
    /// to airborne 3D sweeps.
    pub fn sphere_cast_server(
        &self,
        start_server: [f32; 3],
        end_server: [f32; 3],
        radius: f32,
        dynamic_world: &GeodataWorld,
        barriers: DynamicBarriers<'_>,
    ) -> Option<SphereHit> {
        if !is_finite3(start_server)
            || !is_finite3(end_server)
            || !radius.is_finite()
            || radius < 0.0
        {
            return None;
        }
        if dynamic_world.dynamic_barriers_block_segment(
            f64::from(start_server[0]),
            f64::from(start_server[1]),
            f64::from(start_server[2]),
            f64::from(end_server[0]),
            f64::from(end_server[1]),
            f64::from(end_server[2]),
            barriers,
            false,
        ) {
            let neg_dir = normalize3(sub3(start_server, end_server)).unwrap_or([0.0, 0.0, 1.0]);
            return Some(SphereHit {
                t: 0.0,
                center: start_server,
                contact: start_server,
                normal: neg_dir,
                tri_index: u32::MAX,
                initial_overlap: true,
            });
        }
        let (hit, _missing) = self.sphere_cast_regions_server(start_server, end_server, radius);
        hit
    }

    fn sphere_cast_regions_server(
        &self,
        start_server: [f32; 3],
        end_server: [f32; 3],
        radius: f32,
    ) -> (Option<SphereHit>, bool) {
        let d = sub3(end_server, start_server);
        let seg_len = len3(d);
        let pad_t = if seg_len > 1e-4 && radius > 0.0 {
            (radius / seg_len).min(0.5) as f64
        } else {
            0.0
        };
        let neg_dir = normalize3(mul3(d, -1.0)).unwrap_or([0.0, 0.0, 1.0]);
        let crossed = collect_crossed_regions(
            f64::from(start_server[0]),
            f64::from(start_server[1]),
            f64::from(end_server[0]),
            f64::from(end_server[1]),
        );

        let mut best: Option<SphereHit> = None;
        let mut hit_missing = false;
        for (rx, ry, t0, t1) in crossed {
            let Some(region) = self.get_region(rx, ry) else {
                if self.fail_closed_missing_regions() {
                    let pt = [
                        start_server[0] + d[0] * t0 as f32,
                        start_server[1] + d[1] * t0 as f32,
                        start_server[2] + d[2] * t0 as f32,
                    ];
                    let cand = SphereHit {
                        t: t0 as f32,
                        center: pt,
                        contact: pt,
                        normal: neg_dir,
                        tri_index: u32::MAX,
                        initial_overlap: t0 <= 1e-6,
                    };
                    let replace = match best {
                        None => true,
                        Some(b) => {
                            (cand.initial_overlap && !b.initial_overlap)
                                || (cand.initial_overlap == b.initial_overlap && cand.t < b.t)
                        }
                    };
                    if replace {
                        best = Some(cand);
                        hit_missing = true;
                    }
                }
                continue;
            };
            let s0 = (t0 - pad_t).max(0.0);
            let s1 = (t1 + pad_t).min(1.0);
            if s1 < s0 || (s1 == s0 && seg_len > 1e-4) {
                continue;
            }
            let p0_s = [
                start_server[0] + d[0] * s0 as f32,
                start_server[1] + d[1] * s0 as f32,
                start_server[2] + d[2] * s0 as f32,
            ];
            let p1_s = [
                start_server[0] + d[0] * s1 as f32,
                start_server[1] + d[1] * s1 as f32,
                start_server[2] + d[2] * s1 as f32,
            ];
            let p0_raw = [p0_s[0], p0_s[1], server_to_raw_z(p0_s[2])];
            let p1_raw = [p1_s[0], p1_s[1], server_to_raw_z(p1_s[2])];
            let Some(mut cand) = region.bvh().sphere_cast(p0_raw, p1_raw, radius) else {
                continue;
            };
            let global_t = (s0 + f64::from(cand.t) * (s1 - s0)).clamp(0.0, 1.0) as f32;
            let initial_overlap = cand.initial_overlap && s0 <= 1e-6;
            cand.t = if initial_overlap { 0.0 } else { global_t };
            cand.initial_overlap = initial_overlap;
            cand.center[2] = raw_to_server_z(cand.center[2]);
            cand.contact[2] = raw_to_server_z(cand.contact[2]);
            let replace = match best {
                None => true,
                Some(b) => {
                    (cand.initial_overlap && !b.initial_overlap)
                        || (cand.initial_overlap == b.initial_overlap && cand.t < b.t)
                }
            };
            if replace {
                best = Some(cand);
                hit_missing = false;
            }
        }
        (best, hit_missing)
    }

    fn water_skim_surface_at(&self, pt: [f32; 3], skim_clearance: f32) -> Option<f32> {
        let region = self.get_region(region_x_of(pt[0].floor() as i32), region_y_of(pt[1].floor() as i32))?;
        region.water_volumes()?;
        if let Some((_bot, surf)) = region.water_volume_at_server(pt[0], pt[1], pt[2]) {
            return Some(surf);
        }
        let (_bot, surf) = region.water_volume_at_server(pt[0], pt[1], pt[2] - skim_clearance)?;
        // Allow hovering/landing on solid dry bridges or docks strictly above the water surface.
        if let Some((fz, tag)) = region.floor_z_server(pt[0], pt[1], pt[2], 0.0)
            && tag.is_walkable()
            && fz > surf
            && fz <= pt[2] + 1.0
        {
            return None;
        }
        Some(surf)
    }

    fn water_skim_hit_server(
        &self,
        p0: [f32; 3],
        p1: [f32; 3],
        skim_clearance: f32,
    ) -> Option<SlideTraceHit> {
        let d = sub3(p1, p0);
        let seg_len = len3(d);
        let steps = ((seg_len / WATER_SKIM_SAMPLE_STEP_U).ceil() as usize)
            .clamp(1, WATER_SKIM_MAX_SAMPLES);
        let descending = d[2] < -1e-4;
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            let pt = add3(p0, mul3(d, t));
            let Some(surf) = self.water_skim_surface_at(pt, skim_clearance) else {
                continue;
            };
            let skim_z = surf + skim_clearance;
            if p0[2] <= skim_z {
                if descending {
                    return Some(SlideTraceHit {
                        t: 0.0,
                        normal: [0.0, 0.0, 1.0],
                        initial_overlap: false,
                        is_water_skim: true,
                    });
                }
                continue;
            }
            if p1[2] < skim_z {
                let t_hit = ((p0[2] - skim_z) / (p0[2] - p1[2])).clamp(0.0, 1.0);
                return Some(SlideTraceHit {
                    t: t_hit,
                    normal: [0.0, 0.0, 1.0],
                    initial_overlap: false,
                    is_water_skim: true,
                });
            }
        }
        None
    }

    /// Traces a 3D wyvern flight step in server standing coordinates using
    /// zero-allocation `PM_SlideMove`, `BvhData::sphere_cast`, 3D Z-aware
    /// dynamic barriers, fail-closed missing-region checks, and `RWV1`
    /// water-skim clamping so wyverns never fly dry underwater.
    ///
    /// 2D `virtual_obstacles_block_segment` (no Z bounds) is intentionally not applied
    /// to airborne 3D flight.
    pub fn slide_move_wyvern_server(
        &self,
        start: (i32, i32, i32),
        end: (i32, i32, i32),
        radius: f32,
        dynamic_world: &GeodataWorld,
        barriers: DynamicBarriers<'_>,
    ) -> WyvernFlightResult {
        let start_f = [start.0 as f32, start.1 as f32, start.2 as f32];
        let end_f = [end.0 as f32, end.1 as f32, end.2 as f32];
        if !radius.is_finite() || radius < 0.0 {
            return WyvernFlightResult {
                end: start_f,
                blocked: true,
                bumped_planes: 0,
                hit_water_skim: false,
                denied_reason: Some(WyvernDenyReason::InvalidInput),
            };
        }

        let Some(start_region) = self.get_region(region_x_of(start.0), region_y_of(start.1)) else {
            return WyvernFlightResult {
                end: start_f,
                blocked: true,
                bumped_planes: 0,
                hit_water_skim: false,
                denied_reason: Some(WyvernDenyReason::MissingRegion),
            };
        };
        if self.fail_closed_missing_regions()
            && collect_crossed_regions(
                f64::from(start.0),
                f64::from(start.1),
                f64::from(end.0),
                f64::from(end.1),
            )
            .into_iter()
            .any(|(rx, ry, _, _)| self.get_region(rx, ry).is_none())
        {
            return WyvernFlightResult {
                end: start_f,
                blocked: true,
                bumped_planes: 0,
                hit_water_skim: false,
                denied_reason: Some(WyvernDenyReason::MissingRegion),
            };
        }
        if start_region
            .water_volume_at_server(start_f[0], start_f[1], start_f[2])
            .is_some()
        {
            return WyvernFlightResult {
                end: start_f,
                blocked: true,
                bumped_planes: 0,
                hit_water_skim: true,
                denied_reason: Some(WyvernDenyReason::WaterSubmerged),
            };
        }
        if dynamic_world.dynamic_barriers_block_segment(
            f64::from(start.0),
            f64::from(start.1),
            f64::from(start.2),
            f64::from(end.0),
            f64::from(end.1),
            f64::from(end.2),
            barriers,
            false,
        ) {
            return WyvernFlightResult {
                end: start_f,
                blocked: true,
                bumped_planes: 0,
                hit_water_skim: false,
                denied_reason: Some(WyvernDenyReason::DynamicBarrier),
            };
        }

        let skim_clearance = radius.max(WYVERN_WATER_SKIM_CLEARANCE_U);
        let mut saw_missing = false;
        let mut saw_barrier = false;

        let mut res = pm_slide_move(start_f, end_f, radius, |a, b| {
            let mut best: Option<SlideTraceHit> = None;

            if dynamic_world.dynamic_barriers_block_segment(
                f64::from(a[0]),
                f64::from(a[1]),
                f64::from(a[2]),
                f64::from(b[0]),
                f64::from(b[1]),
                f64::from(b[2]),
                barriers,
                false,
            ) {
                saw_barrier = true;
                let n = normalize3(sub3(a, b)).unwrap_or([0.0, 0.0, 1.0]);
                best = Some(SlideTraceHit {
                    t: 0.0,
                    normal: n,
                    initial_overlap: true,
                    is_water_skim: false,
                });
            }

            let (bvh_hit, hit_missing) = self.sphere_cast_regions_server(a, b, radius);
            if let Some(h) = bvh_hit {
                let cand = SlideTraceHit {
                    t: h.t,
                    normal: h.normal,
                    initial_overlap: h.initial_overlap,
                    is_water_skim: false,
                };
                if is_better_hit(best, cand) {
                    best = Some(cand);
                    if hit_missing {
                        saw_missing = true;
                    }
                }
            }

            if let Some(skim) = self.water_skim_hit_server(a, b, skim_clearance)
                && is_better_hit(best, skim)
            {
                best = Some(skim);
            }
            best
        });

        let end_rx = region_x_of(res.end[0].floor() as i32);
        let end_ry = region_y_of(res.end[1].floor() as i32);
        if self.fail_closed_missing_regions() && self.get_region(end_rx, end_ry).is_none() {
            return WyvernFlightResult {
                end: start_f,
                blocked: true,
                bumped_planes: res.bumped_planes,
                hit_water_skim: res.hit_water_skim,
                denied_reason: Some(WyvernDenyReason::MissingRegion),
            };
        }
        if let Some(end_region) = self.get_region(end_rx, end_ry)
            && end_region
                .water_volume_at_server(res.end[0], res.end[1], res.end[2])
                .is_some()
        {
            return WyvernFlightResult {
                end: start_f,
                blocked: true,
                bumped_planes: res.bumped_planes,
                hit_water_skim: true,
                denied_reason: Some(WyvernDenyReason::WaterSubmerged),
            };
        }
        let moved_sq = dot3(sub3(res.end, start_f), sub3(res.end, start_f));
        if moved_sq <= 1e-6 && res.denied_reason.is_none() {
            if saw_missing {
                res.denied_reason = Some(WyvernDenyReason::MissingRegion);
            } else if saw_barrier {
                res.denied_reason = Some(WyvernDenyReason::DynamicBarrier);
            }
        }
        res
    }

    /// Queries honest `RNM1` `PolyMeta::is_sky_occluded()` for the polygon within
    /// `128u` vertically of `(x, y, z)`. Returns `None` when the region is missing,
    /// lacks `RNM1_FLAG_HAS_SKY_OCCLUDED`, or has no nearby polygon.
    pub fn is_sky_occluded_server(&self, x: i32, y: i32, z: i32) -> Option<bool> {
        let region = self.get_region(region_x_of(x), region_y_of(y))?;
        if !region.has_sky_occluded() {
            return None;
        }
        let pid = region.find_poly_containing_xy_near_z_raw(
            [x as f32, y as f32, server_to_raw_z(z as f32)],
            SKY_OCCLUDED_FLOOR_TOL_U,
        )?;
        region.poly_sky_occluded(pid)
    }

    /// Checks whether a wyvern may fly or mount at server standing point `(x, y, z)`.
    ///
    /// Fails closed on missing regions when `fail_closed_missing_regions()` is set,
    /// blocks near-floor polygons marked `SkyOccluded` (`|z - poly_z| <= 128u`), and
    /// blocks points with an overhead BVH ceiling within [`WYVERN_MIN_FLY_CEILING_U`],
    /// while permitting open-sky flight high above roofs.
    pub fn can_fly_at_server(&self, x: i32, y: i32, z: i32) -> bool {
        let Some(region) = self.get_region(region_x_of(x), region_y_of(y)) else {
            return !self.fail_closed_missing_regions();
        };
        if self.is_sky_occluded_server(x, y, z) == Some(true) {
            return false;
        }
        region
            .raycast_server(
                [x as f32, y as f32, z as f32 + 2.0],
                [x as f32, y as f32, z as f32 + WYVERN_MIN_FLY_CEILING_U],
            )
            .is_none()
    }

    /// Downward BVH raycast from `z + 4.0` to `z - max_drop.max(1.0)` in server
    /// standing coordinates, accepting only upward-facing surfaces (`normal[2] > 0.5`).
    pub fn ground_z_raycast_server(
        &self,
        x: i32,
        y: i32,
        z: i32,
        max_drop: f32,
    ) -> Option<(f32, [f32; 3])> {
        if !max_drop.is_finite() {
            return None;
        }
        let region = self.get_region(region_x_of(x), region_y_of(y))?;
        let drop = max_drop.max(1.0);
        let hit = region.raycast_server(
            [x as f32, y as f32, z as f32 + 4.0],
            [x as f32, y as f32, z as f32 - drop],
        )?;
        if hit.normal[2] <= 0.5 {
            return None;
        }
        Some((hit.point[2], hit.normal))
    }
}
