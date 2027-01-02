//! Liquid classification, hysteresis, water-column sampling, and shoreline
//! dock probes in server standing space (`server_z = raw_z + SERVER_Z_OFFSET`).
//!
//! `l2g2_core::WATER_SURFACE_BAND_Z` (`16.0`) remains untouched and strictly
//! reserved for surface click targets; water-column depth queries here always
//! pass `max_probe_up = 0.0` so dry piers/decks above the water surface are
//! never grabbed as seabed.

use l2g2_core::{L2g2Region, WaterKind};

use crate::{L2g2Backend, collect_crossed_regions, region_x_of, region_y_of};

/// Water depth (UE2 units) strictly exceeded to enter swimming (`SurfaceSwim` / `Submerged`).
pub const SWIM_DEPTH_ENTER_U: f32 = l2g2_core::SWIM_DEPTH_THRESHOLD;
/// Water depth (UE2 units) at or below which swimming exits back to `Wading` (`enter > exit`).
pub const SWIM_DEPTH_EXIT_U: f32 = 42.0;
/// Eye offset (UE2 units) below water surface required to enter `Submerged`.
pub const SUBMERGE_EYE_ENTER_OFFSET_U: f32 = 0.0;
/// Eye offset (UE2 units) above water surface allowed before exiting `Submerged` to `SurfaceSwim`.
pub const SUBMERGE_EYE_EXIT_OFFSET_U: f32 = 4.0;
/// Maximum height above a water surface where a solid bed still classifies as dry ground.
pub const DRY_GROUND_ABOVE_WATER_MAX_Z: f64 = 128.0;
/// Fallback eye height (UE2 units) when actor collision half-height is invalid.
pub const DEFAULT_EYE_HEIGHT_U: f32 = 48.0;

/// Maximum forward horizontal scan distance (UE2 units) for dock/shoreline step probes.
const MAX_DOCK_PROBE_DIST_U: f32 = 256.0;
/// Maximum dry deck elevation (UE2 units) above water surface accepted by dock probes.
const MAX_DOCK_STEP_UP_U: f32 = 64.0;

/// Converts a UE2 collision half-height (`collision_size`) to a clamped standing
/// head/eye height in `[36.0, 56.0]`, falling back to [`DEFAULT_EYE_HEIGHT_U`]
/// when `collision_size` is non-finite or `<= 0.0`.
#[inline]
pub fn head_height_for_size(collision_size: f64) -> f32 {
    if !collision_size.is_finite() || collision_size <= 0.0 {
        return DEFAULT_EYE_HEIGHT_U;
    }
    (2.0 * collision_size).clamp(36.0, 56.0) as f32
}

/// Authoritative liquid state for an actor, separating shallow wading from swimming
/// and surface swimming from eye-submerged drowning.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LiquidStatus {
    #[default]
    Dry,
    Wading,
    SurfaceSwim,
    Submerged,
}

impl LiquidStatus {
    #[inline]
    pub const fn is_wet(self) -> bool {
        !matches!(self, Self::Dry)
    }

    #[inline]
    pub const fn is_wading(self) -> bool {
        matches!(self, Self::Wading)
    }

    #[inline]
    pub const fn is_swimming(self) -> bool {
        matches!(self, Self::SurfaceSwim | Self::Submerged)
    }

    #[inline]
    pub const fn is_submerged(self) -> bool {
        matches!(self, Self::Submerged)
    }
}

/// Sampled vertical water column at `(x, y)` in server standing coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaterColumn {
    pub bottom_server: f32,
    pub surface_server: f32,
    pub bed_z_server: Option<f32>,
    pub water_kind: WaterKind,
}

impl WaterColumn {
    /// Effective water column depth in UE2 units (`0.0` if non-finite or negative).
    #[inline]
    pub fn depth_u(&self) -> f32 {
        let raw = match self.bed_z_server {
            Some(bed) => self.surface_server - bed,
            None => self.surface_server - self.bottom_server,
        };
        if raw.is_finite() { raw.max(0.0) } else { 0.0 }
    }
}

/// Classifies an actor's [`LiquidStatus`] with enter/exit hysteresis on both
/// wading-vs-swim depth (`48.0 > 42.0`) and surface-vs-submerged eye height (`0.0 / +4.0`).
pub fn classify_liquid_status(
    prev: LiquidStatus,
    feet_z: f32,
    eye_height: f32,
    column: Option<WaterColumn>,
) -> LiquidStatus {
    let Some(column) = column else {
        return LiquidStatus::Dry;
    };
    if !feet_z.is_finite()
        || !column.surface_server.is_finite()
        || !column.bottom_server.is_finite()
    {
        return LiquidStatus::Dry;
    }
    if let Some(bed) = column.bed_z_server
        && bed.is_finite()
        && bed > column.surface_server
        && bed - column.surface_server <= DRY_GROUND_ABOVE_WATER_MAX_Z as f32
    {
        return LiquidStatus::Dry;
    }
    if feet_z > column.surface_server {
        return LiquidStatus::Dry;
    }

    let depth = column.depth_u();
    let swim_threshold = if prev.is_swimming() {
        SWIM_DEPTH_EXIT_U
    } else {
        SWIM_DEPTH_ENTER_U
    };
    if depth <= swim_threshold {
        return LiquidStatus::Wading;
    }

    let safe_eye = if eye_height.is_finite() {
        eye_height.max(0.0)
    } else {
        DEFAULT_EYE_HEIGHT_U
    };
    let eye_z = feet_z + safe_eye;
    if prev.is_submerged() {
        if eye_z <= column.surface_server + SUBMERGE_EYE_EXIT_OFFSET_U {
            LiquidStatus::Submerged
        } else {
            LiquidStatus::SurfaceSwim
        }
    } else if eye_z < column.surface_server - SUBMERGE_EYE_ENTER_OFFSET_U {
        LiquidStatus::Submerged
    } else {
        LiquidStatus::SurfaceSwim
    }
}

/// Samples a [`WaterColumn`] from an `L2g2Region` in server standing coordinates.
///
/// Uses `max_probe_up = 0.0` at `surface_server` so dry piers/decks above the
/// water surface are never snapped upward as seabed.
pub fn region_water_column_server(
    region: &L2g2Region,
    x: f32,
    y: f32,
    z_server: f32,
) -> Option<WaterColumn> {
    let (bottom_server, surface_server) = region.water_volume_at_server(x, y, z_server)?;
    let bed_z_server = region
        .floor_z_server(x, y, surface_server, 0.0)
        .map(|(bed, _tag)| bed);
    let water_kind = region
        .water_kind_at_server(x, y, z_server)
        .unwrap_or(WaterKind::Unknown);
    Some(WaterColumn {
        bottom_server,
        surface_server,
        bed_z_server,
        water_kind,
    })
}

impl L2g2Backend {
    /// Samples the authoritative `RWV1` [`WaterColumn`] at server point `(x, y, z)`.
    pub fn water_column_server(&self, x: i32, y: i32, z: i32) -> Option<WaterColumn> {
        let rx = region_x_of(x);
        let ry = region_y_of(y);
        let region = self.get_region(rx, ry)?;
        region_water_column_server(region, x as f32, y as f32, z as f32)
    }

    /// Probes a short forward step from a point in water onto walkable dry ground
    /// (shoreline or dock deck) strictly above the starting water surface.
    pub fn forward_dock_probe_server(
        &self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        max_probe_dist: f32,
    ) -> Option<(i32, i32, i32)> {
        if !max_probe_dist.is_finite() || max_probe_dist <= 0.0 {
            return None;
        }
        let col = self.water_column_server(from.0, from.1, from.2)?;
        let water_surface = col.surface_server;
        let dx = (to.0 - from.0) as f32;
        let dy = (to.1 - from.1) as f32;
        let horiz = dx.hypot(dy);
        if !horiz.is_finite() || horiz <= 1e-3 {
            return None;
        }
        let ux = dx / horiz;
        let uy = dy / horiz;
        let cap = max_probe_dist.min(MAX_DOCK_PROBE_DIST_U);
        let steps = (cap / 16.0).ceil().max(1.0) as usize;
        let min_clear = self.min_walk_clearance();

        for i in 1..=steps {
            let dist = (i as f32 * 16.0).min(cap);
            let px = from.0 as f32 + ux * dist;
            let py = from.1 as f32 + uy * dist;
            let px_i = px.round() as i32;
            let py_i = py.round() as i32;
            let Some(region) = self.get_region(region_x_of(px_i), region_y_of(py_i)) else {
                continue;
            };
            let Some((floor_z, tag)) =
                region.floor_z_server(px, py, water_surface + 1.0, MAX_DOCK_STEP_UP_U)
            else {
                continue;
            };
            if !tag.is_walkable() {
                continue;
            }
            if floor_z <= water_surface || floor_z - water_surface > MAX_DOCK_STEP_UP_U {
                continue;
            }
            if region.water_volume_at_server(px, py, floor_z).is_some() {
                continue;
            }
            if min_clear > 0.0
                && region.has_ceiling_within_server([px, py, floor_z + 1.0], min_clear)
            {
                continue;
            }
            let ray_a = [
                from.0 as f32,
                from.1 as f32,
                floor_z.max(water_surface) + 4.0,
            ];
            let ray_b = [px, py, floor_z + 4.0];
            if self.segment_blocked_by_bvh(ray_a, ray_b) {
                continue;
            }
            return Some((px_i, py_i, floor_z.round() as i32));
        }
        None
    }

    fn segment_blocked_by_bvh(&self, a: [f32; 3], b: [f32; 3]) -> bool {
        let crossed = collect_crossed_regions(
            f64::from(a[0]),
            f64::from(a[1]),
            f64::from(b[0]),
            f64::from(b[1]),
        );
        for (rx, ry, t0, t1) in crossed {
            let Some(region) = self.get_region(rx, ry) else {
                if self.fail_closed_missing_regions() {
                    return true;
                }
                continue;
            };
            if t1 <= t0 {
                continue;
            }
            let p0 = [
                a[0] + (b[0] - a[0]) * t0 as f32,
                a[1] + (b[1] - a[1]) * t0 as f32,
                a[2] + (b[2] - a[2]) * t0 as f32,
            ];
            let p1 = [
                a[0] + (b[0] - a[0]) * t1 as f32,
                a[1] + (b[1] - a[1]) * t1 as f32,
                a[2] + (b[2] - a[2]) * t1 as f32,
            ];
            if region.raycast_server(p0, p1).is_some() {
                return true;
            }
        }
        false
    }
}
