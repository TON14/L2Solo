//! Safe L2J geodata loader built on `l2-geodata-core`.
//!
//! The JS server reads `data/Geodata/<rx>_<ry>.l2j` into shared buffers and
//! builds a 256x256 block offset index. This module does the same per region
//! on demand and feeds `GeodataWorld::register_region` so the living world can
//! path siege attackers across real terrain instead of straight lines.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{fence, AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use l2_c4_protocol::door_packets::{encode_door_info, encode_door_status_update};
use l2_c4_protocol::game_responses::encode_delete_ob;
use l2_geodata_core::{
    castle_door_plane_from_geometry, collect_crossed_regions, AbShadowStats, CastleBarriers,
    CastleDoorPlane, DynamicBarriers, FindPathOutcome, FindPathOptions, GardenDoorCycle,
    GardenDoorState, GeodataBackend, GeodataWorld, L2g2Backend, LegacyL2jBackend, ObstacleShape,
    RegionData, L2G2_DISMOUNT_SEARCH_RADIUS, L2G2_MIN_WALK_CLEARANCE,
};
pub(super) use l2_geodata_core::backend::los_eye_offset_for_size;
pub(super) use l2_geodata_core::{
    DismountOutcome, GeoWalkResult, GeodataFormat, L2g2Region, ShadowMismatchSample, ShadowOp,
    SurfaceTag,
};
use l2_siege_core::catalog_data::{CASTLE_DEFS, GLUDIO_DEF};

use crate::data_loader::{ClanHallDoorDef, LoadedWorldData};

use super::npc_world::NpcWorld;
use super::perf::{elapsed_us, SharedPerfCollector};
use super::{queue_send, ConnPhase, OutboundCmd, WorldState};

#[cfg(test)]
const BLOCKS: usize = l2_geodata_core::L2J_REGION_BLOCKS;

/// Shared zero-copy `.l2j` region cache used across `WorldState.geodata` and
/// the off-tick `l2-geodata` worker thread so regions are parsed only once.
pub(super) type SharedRegionCache = Arc<Mutex<HashMap<(i32, i32), Arc<RegionData>>>>;

const SHADOW_LOG_CAP: usize = 20;
const L2G2_LOAD_LOG_CAP: usize = 16;

/// Talking Island Center Obelisk (solid) polygon captured around the physical
/// collision edge in region `17_25`, matching `VirtualObstacles/TalkingIsland.js`.
const TALKING_ISLAND_OBELISK: &[(f64, f64)] = &[
    (-83947.0, 243037.0),
    (-84031.0, 243018.0),
    (-84059.0, 242923.0),
    (-84141.0, 242814.0),
    (-84244.0, 242781.0),
    (-84339.0, 242801.0),
    (-84450.0, 242886.0),
    (-84480.0, 242977.0),
    (-84464.0, 243076.0),
    (-84380.0, 243187.0),
    (-84287.0, 243224.0),
    (-84187.0, 243208.0),
    (-84079.0, 243124.0),
];

fn talking_island_obelisk_shape() -> ObstacleShape {
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for &(px, py) in TALKING_ISLAND_OBELISK {
        min_x = min_x.min(px);
        max_x = max_x.max(px);
        min_y = min_y.min(py);
        max_y = max_y.max(py);
    }
    ObstacleShape::Polygon {
        points: TALKING_ISLAND_OBELISK.to_vec(),
        min_x,
        max_x,
        min_y,
        max_y,
    }
}

#[cfg_attr(not(feature = "bots"), allow(dead_code))]
pub(super) fn register_default_virtual_obstacles(world: &mut GeodataWorld) {
    // Static single 13-vertex polygon cannot exceed GeodataWorld's obstacle limits.
    let _ = world.set_region_obstacles(17, 25, vec![talking_island_obelisk_shape()]);
}

pub(super) const SIEGE_CASTLE_COUNT: usize = 7;
const INITIAL_GOE_DOOR_OBJECT_ID: u32 = 800_000;
const MAX_GOE_DOOR_OBJECT_ID: u32 = 899_999;

/// Live runtime state for one Garden of Eva timed door (`800_000..=899_999`).
#[derive(Clone, Debug)]
pub(super) struct GardenOfEvaDoorState {
    pub object_id: u32,
    pub door_id: u32,
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub max_hp: i64,
    pub open: bool,
}

/// Lock-free dynamic barrier masks shared between main-thread `WorldState.geodata`,
/// the off-tick `l2-geodata` worker thread, and living-world segment checks.
/// The 128-bit `clan_hall_closed_mask` is stored as two `AtomicU64` words guarded
/// by an even/odd sequence counter (writers serialized by `clan_hall_mask_write`)
/// so readers stay lock-free without observing torn low/high snapshots.
#[derive(Debug)]
pub(super) struct SharedDynamicBarriers {
    garden_closed: AtomicBool,
    garden_doors: OnceLock<Vec<[f64; 6]>>,
    siege_masks: [AtomicI32; SIEGE_CASTLE_COUNT],
    clan_hall_mask_write: Mutex<()>,
    clan_hall_mask_seq: AtomicU64,
    clan_hall_closed_lo: AtomicU64,
    clan_hall_closed_hi: AtomicU64,
    clan_hall_barriers: OnceLock<Vec<CastleBarriers>>,
    /// Shared `.l2g2` region cache piggybacking on the existing barrier handle so
    /// main-thread `WorldState.geodata` and the off-tick `l2-geodata` worker parse
    /// each `.l2g2` file once without changing `SharedRegionCache`.
    l2g2_cache: Mutex<HashMap<(i32, i32), Arc<L2g2Region>>>,
}

impl SharedDynamicBarriers {
    pub(super) fn from_defaults(default_masks: [i32; SIEGE_CASTLE_COUNT]) -> Self {
        Self {
            garden_closed: AtomicBool::new(false),
            garden_doors: OnceLock::new(),
            siege_masks: std::array::from_fn(|i| AtomicI32::new(default_masks[i])),
            clan_hall_mask_write: Mutex::new(()),
            clan_hall_mask_seq: AtomicU64::new(0),
            clan_hall_closed_lo: AtomicU64::new(0),
            clan_hall_closed_hi: AtomicU64::new(0),
            clan_hall_barriers: OnceLock::new(),
            l2g2_cache: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn get_l2g2_region(&self, rx: i32, ry: i32) -> Option<Arc<L2g2Region>> {
        self.l2g2_cache
            .lock()
            .ok()
            .and_then(|map| map.get(&(rx, ry)).cloned())
    }

    pub(super) fn insert_l2g2_region(&self, rx: i32, ry: i32, region: Arc<L2g2Region>) {
        if let Ok(mut map) = self.l2g2_cache.lock() {
            map.entry((rx, ry)).or_insert(region);
        }
    }

    #[cfg_attr(not(feature = "bots"), allow(dead_code))]
    pub(super) fn l2g2_region_snapshot(
        &self,
        loaded: &HashSet<(i32, i32)>,
        failed: &HashSet<(i32, i32)>,
    ) -> Vec<((i32, i32), Arc<L2g2Region>)> {
        match self.l2g2_cache.lock() {
            Ok(map) => map
                .iter()
                .filter(|(k, _)| !loaded.contains(k) && !failed.contains(k))
                .map(|(k, v)| (*k, Arc::clone(v)))
                .collect(),
            Err(err) => {
                eprintln!("geodata: failed to lock l2g2 cache: {err}");
                Vec::new()
            }
        }
    }

    pub(super) fn set_garden_closed(&self, closed: bool) {
        self.garden_closed.store(closed, Ordering::Release);
    }

    pub(super) fn set_garden_doors(&self, doors: Vec<[f64; 6]>) {
        let _ = self.garden_doors.set(doors);
    }

    pub(super) fn garden_doors(&self) -> Option<&[[f64; 6]]> {
        self.garden_doors.get().map(Vec::as_slice)
    }

    pub(super) fn set_siege_mask(&self, castle_id: u32, mask: i32) {
        if let Some(slot) = castle_id
            .checked_sub(1)
            .and_then(|i| self.siege_masks.get(i as usize))
        {
            slot.store(mask, Ordering::Release);
        }
    }

    pub(super) fn set_clan_hall_barriers(&self, halls: Vec<CastleBarriers>) {
        let _ = self.clan_hall_barriers.set(halls);
    }

    pub(super) fn clan_hall_barriers(&self) -> Option<&[CastleBarriers]> {
        self.clan_hall_barriers.get().map(Vec::as_slice)
    }

    #[inline]
    fn write_clan_hall_mask_locked(&self, lo: u64, hi: u64) {
        let seq = self.clan_hall_mask_seq.load(Ordering::Relaxed);
        self.clan_hall_mask_seq
            .store(seq.wrapping_add(1), Ordering::Relaxed);
        self.clan_hall_closed_lo.store(lo, Ordering::Release);
        self.clan_hall_closed_hi.store(hi, Ordering::Release);
        self.clan_hall_mask_seq
            .store(seq.wrapping_add(2), Ordering::Release);
    }

    pub(super) fn set_clan_hall_closed_mask(&self, mask: u128) {
        let _guard = self
            .clan_hall_mask_write
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let lo = mask as u64;
        let hi = (mask >> 64) as u64;
        if self.clan_hall_closed_lo.load(Ordering::Relaxed) == lo
            && self.clan_hall_closed_hi.load(Ordering::Relaxed) == hi
        {
            return;
        }
        self.write_clan_hall_mask_locked(lo, hi);
    }

    pub(super) fn set_clan_hall_bit(&self, bit: u8, closed: bool) {
        if bit >= 128 {
            return;
        }
        let _guard = self
            .clan_hall_mask_write
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cur_lo = self.clan_hall_closed_lo.load(Ordering::Relaxed);
        let cur_hi = self.clan_hall_closed_hi.load(Ordering::Relaxed);
        let (new_lo, new_hi) = if bit < 64 {
            let flag = 1u64 << bit;
            let lo = if closed { cur_lo | flag } else { cur_lo & !flag };
            (lo, cur_hi)
        } else {
            let flag = 1u64 << (bit - 64);
            let hi = if closed { cur_hi | flag } else { cur_hi & !flag };
            (cur_lo, hi)
        };
        if new_lo == cur_lo && new_hi == cur_hi {
            return;
        }
        self.write_clan_hall_mask_locked(new_lo, new_hi);
    }

    #[inline]
    fn load_clan_hall_closed_mask(&self) -> u128 {
        loop {
            let s1 = self.clan_hall_mask_seq.load(Ordering::Acquire);
            if (s1 & 1) != 0 {
                std::hint::spin_loop();
                continue;
            }
            let lo = self.clan_hall_closed_lo.load(Ordering::Relaxed);
            let hi = self.clan_hall_closed_hi.load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            let s2 = self.clan_hall_mask_seq.load(Ordering::Relaxed);
            if s1 == s2 {
                return u128::from(lo) | (u128::from(hi) << 64);
            }
        }
    }

    #[inline]
    pub(super) fn snapshot(&self) -> (bool, [i32; SIEGE_CASTLE_COUNT], u128) {
        (
            self.garden_closed.load(Ordering::Acquire),
            std::array::from_fn(|i| self.siege_masks[i].load(Ordering::Acquire)),
            self.load_clan_hall_closed_mask(),
        )
    }
}

pub(super) type SharedDynamicBarriersHandle = Arc<SharedDynamicBarriers>;

pub(super) fn build_siege_castle_barriers() -> (Vec<CastleBarriers>, [i32; SIEGE_CASTLE_COUNT]) {
    let mut castles = Vec::with_capacity(SIEGE_CASTLE_COUNT);
    let mut default_masks = [0i32; SIEGE_CASTLE_COUNT];
    let defs = [
        GLUDIO_DEF.doors,
        CASTLE_DEFS[0].doors,
        CASTLE_DEFS[1].doors,
        CASTLE_DEFS[2].doors,
        CASTLE_DEFS[3].doors,
        CASTLE_DEFS[4].doors,
        CASTLE_DEFS[5].doors,
    ];
    for (idx, door_defs) in defs.iter().enumerate() {
        let mut bounds = [
            f64::INFINITY,
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ];
        let mut doors = Vec::with_capacity(door_defs.len());
        let mut mask = 0i32;
        for (bit, def) in door_defs.iter().enumerate() {
            // Match Siege/Barriers.js: expand castle AABB X/Y by +/-1 to seal gate-leaf seams.
            bounds[0] = bounds[0].min(def.bounds[0] - 1.0);
            bounds[1] = bounds[1].min(def.bounds[1] - 1.0);
            bounds[2] = bounds[2].min(def.bounds[2]);
            bounds[3] = bounds[3].max(def.bounds[3] + 1.0);
            bounds[4] = bounds[4].max(def.bounds[4] + 1.0);
            bounds[5] = bounds[5].max(def.bounds[5]);
            let plane = castle_door_plane_from_geometry(
                def.position.loc_x,
                def.position.loc_y,
                def.position.loc_z,
                def.bounds,
                def.footprint,
                def.group == "wall",
            )
            .unwrap_or(CastleDoorPlane {
                pos_x: def.position.loc_x,
                pos_y: def.position.loc_y,
                pos_z: def.position.loc_z,
                tx: 1.0,
                ty: 0.0,
                nx: 0.0,
                ny: 1.0,
                min_z: def.bounds[2],
                max_z: def.bounds[5],
                min_along: 0.0,
                max_along: 0.0,
                plane: def.position.loc_y,
            });
            doors.push(plane);
            if !def.default_open && bit < 31 {
                mask |= 1i32 << bit;
            }
        }
        if door_defs.is_empty() {
            bounds = [0.0; 6];
        }
        castles.push(CastleBarriers { bounds, doors });
        default_masks[idx] = mask;
    }
    (castles, default_masks)
}

/// Builds a door plane across two world endpoints `(x0, y0)..(x1, y1)`,
/// extending `pad` world units along the tangent into the flanking jamb walls.
fn segment_door_plane(
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    min_z: f64,
    max_z: f64,
    pad: f64,
) -> Option<CastleDoorPlane> {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len = dx.hypot(dy);
    if !len.is_finite() || len <= 1e-9 {
        return None;
    }
    let tx = dx / len;
    let ty = dy / len;
    let nx = -ty;
    let ny = tx;
    let a0 = x0 * tx + y0 * ty;
    let a1 = x1 * tx + y1 * ty;
    let min_along = a0.min(a1) - pad;
    let max_along = a0.max(a1) + pad;
    let plane = ((x0 * nx + y0 * ny) + (x1 * nx + y1 * ny)) * 0.5;
    Some(CastleDoorPlane {
        pos_x: (x0 + x1) * 0.5,
        pos_y: (y0 + y1) * 0.5,
        pos_z: (min_z + max_z) * 0.5,
        tx,
        ty,
        nx,
        ny,
        min_z,
        max_z,
        min_along,
        max_along,
        plane,
    })
}

/// Verified `22_22.l2j` doorway spans for the 5 Giran clan halls whose
/// `data/ClanHalls/doors.json` records a single shared jamb point per pair.
fn giran_ch_door_span(hall_id: i64) -> Option<(f64, f64, f64, f64, f64, f64)> {
    match hall_id {
        42 => Some((78_512.0, 148_320.0, 78_608.0, 148_320.0, -3_650.0, -3_300.0)),
        43 => Some((81_824.0, 145_264.0, 81_824.0, 145_360.0, -3_600.0, -3_250.0)),
        44 => Some((83_600.0, 145_280.0, 83_600.0, 145_376.0, -3_472.0, -3_100.0)),
        45 => Some((81_184.0, 151_552.0, 81_184.0, 151_648.0, -3_590.0, -3_260.0)),
        46 => Some((81_872.0, 151_840.0, 81_872.0, 151_936.0, -3_590.0, -3_260.0)),
        _ => None,
    }
}

/// Builds dynamic `CastleBarriers` groups and a deterministic `hall_id -> bit`
/// map for all clan hall doorways without modifying the pinned door catalog.
pub(super) fn build_clan_hall_barriers(
    defs: &[ClanHallDoorDef],
) -> (Vec<CastleBarriers>, HashMap<i64, u8>) {
    let mut by_hall: BTreeMap<i64, Vec<&ClanHallDoorDef>> = BTreeMap::new();
    for def in defs {
        by_hall.entry(def.hall_id).or_default().push(def);
    }
    let mut groups = Vec::new();
    let mut bit_by_hall = HashMap::new();
    for (hall_id, hall_doors) in by_hall {
        let Ok(bit) = u8::try_from(groups.len()) else {
            break;
        };
        if bit >= 128 {
            eprintln!("geodata: clan hall barrier mask saturated at hall {hall_id}");
            break;
        }
        let mut planes = Vec::new();
        let mut bounds = [
            f64::INFINITY,
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ];
        let mut push_span = |x0: f64, y0: f64, x1: f64, y1: f64, min_z: f64, max_z: f64, pad: f64| {
            if let Some(plane) = segment_door_plane(x0, y0, x1, y1, min_z, max_z, pad) {
                let min_x = x0.min(x1) - pad;
                let max_x = x0.max(x1) + pad;
                let min_y = y0.min(y1) - pad;
                let max_y = y0.max(y1) + pad;
                bounds[0] = bounds[0].min(min_x);
                bounds[1] = bounds[1].min(min_y);
                bounds[2] = bounds[2].min(min_z);
                bounds[3] = bounds[3].max(max_x);
                bounds[4] = bounds[4].max(max_y);
                bounds[5] = bounds[5].max(max_z);
                planes.push(plane);
            }
        };
        if let Some((x0, y0, x1, y1, min_z, max_z)) = giran_ch_door_span(hall_id) {
            push_span(x0, y0, x1, y1, min_z, max_z, 8.0);
        } else {
            let mut used = vec![false; hall_doors.len()];
            for i in 0..hall_doors.len() {
                if used[i] {
                    continue;
                }
                used[i] = true;
                let a = hall_doors[i];
                let mut best_j = None;
                let mut best_dist = f64::INFINITY;
                for (j, b) in hall_doors.iter().enumerate().skip(i + 1) {
                    if used[j] {
                        continue;
                    }
                    let d = (f64::from(a.loc_x) - f64::from(b.loc_x))
                        .hypot(f64::from(a.loc_y) - f64::from(b.loc_y));
                    if d < best_dist {
                        best_dist = d;
                        best_j = Some(j);
                    }
                }
                if let Some(j) = best_j
                    && best_dist >= 1.0
                {
                    used[j] = true;
                    let b = hall_doors[j];
                    let min_z = f64::from(a.loc_z.min(b.loc_z)) - 80.0;
                    let max_z = f64::from(a.loc_z.max(b.loc_z)) + 260.0;
                    push_span(
                        f64::from(a.loc_x),
                        f64::from(a.loc_y),
                        f64::from(b.loc_x),
                        f64::from(b.loc_y),
                        min_z,
                        max_z,
                        20.0,
                    );
                }
            }
        }
        if !planes.is_empty() {
            bit_by_hall.insert(hall_id, bit);
            groups.push(CastleBarriers { bounds, doors: planes });
        }
    }
    (groups, bit_by_hall)
}

/// Builds a blocking plane and padded AABB for a cataloged world door.
/// Diagonal doors use their verified jamb-to-jamb diagonal from the region
/// geometry rather than an axis-aligned midline so closed leaves cannot leak
/// diagonal segments or leave a center-seam gap.
fn world_door_plane(def: &crate::data_loader::WorldDoorDef) -> Option<(CastleDoorPlane, [f64; 6])> {
    let b = def.bounds?;
    let (x0, y0, x1, y1, pad) = match def.id {
        // NW -> SE diagonals (paired leaves sharing a jamb or wall-to-wall opening).
        21_240_001 | 23_170_001 | 23_180_001 | 23_180_002 | 23_180_005 | 23_180_006
        | 24_210_006 => (b[0], b[1], b[3], b[4], 1.0),
        22_170_001 | 22_170_002 | 24_140_001 | 24_140_002 | 24_140_005 | 24_140_006 => {
            (b[0], b[1], b[3], b[4], 2.0)
        }
        // SW -> NE diagonals (paired leaves sharing a jamb or wall-to-wall opening).
        23_180_003 | 23_180_004 | 24_170_001 | 24_210_005 => (b[0], b[4], b[3], b[1], 1.0),
        24_140_003 | 24_140_004 | 24_140_007 | 24_140_008 => (b[0], b[4], b[3], b[1], 2.0),
        _ => {
            let dx = (b[3] - b[0]).abs();
            let dy = (b[4] - b[1]).abs();
            if dx >= dy {
                let my = (b[1] + b[4]) * 0.5;
                (b[0], my, b[3], my, 1.0)
            } else {
                let mx = (b[0] + b[3]) * 0.5;
                (mx, b[1], mx, b[4], 1.0)
            }
        }
    };
    let plane = segment_door_plane(x0, y0, x1, y1, b[2], b[5], pad)?;
    let bounds = [b[0] - pad, b[1] - pad, b[2], b[3] + pad, b[4] + pad, b[5]];
    Some((plane, bounds))
}

pub(super) struct NativeGeodata {
    dir: PathBuf,
    format: GeodataFormat,
    world: GeodataWorld,
    loaded: HashSet<(i32, i32)>,
    missing: HashSet<(i32, i32)>,
    l2g2: L2g2Backend,
    l2g2_loaded: HashSet<(i32, i32)>,
    l2g2_missing: HashSet<(i32, i32)>,
    l2g2_logged_loads: usize,
    l2j_fallback_logged: HashSet<(i32, i32)>,
    shadow_stats: AbShadowStats,
    shadow_logged: usize,
    cache: SharedRegionCache,
    perf: Option<SharedPerfCollector>,
    barriers: SharedDynamicBarriersHandle,
    clan_hall_bit_by_id: HashMap<i64, u8>,
    world_door_bit_by_id: HashMap<u32, u8>,
    world_door_bits_by_hall: HashMap<i64, Vec<u8>>,
    ch_barriers_synced: bool,
    garden_doors_synced: bool,
    water_zones: Vec<l2_world_data::zones::WaterZone>,
}

impl std::fmt::Debug for NativeGeodata {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeGeodata")
            .field("format", &self.format.as_str())
            .field("loaded", &self.loaded.len())
            .field("missing", &self.missing.len())
            .field("l2g2_loaded", &self.l2g2_loaded.len())
            .field("l2g2_missing", &self.l2g2_missing.len())
            .field("shadow_mismatches", &self.shadow_stats.total_mismatches())
            .finish()
    }
}

impl NativeGeodata {
    pub(super) fn new(dir: PathBuf) -> Self {
        Self::new_with_cache(dir, Arc::new(Mutex::new(HashMap::new())))
    }

    #[allow(dead_code)]
    pub(super) fn new_with_format(dir: PathBuf, format: GeodataFormat) -> Self {
        let (_, default_masks) = build_siege_castle_barriers();
        let barriers = Arc::new(SharedDynamicBarriers::from_defaults(default_masks));
        Self::new_with_shared_and_format(
            dir,
            Arc::new(Mutex::new(HashMap::new())),
            barriers,
            format,
        )
    }

    pub(super) fn new_with_cache(dir: PathBuf, cache: SharedRegionCache) -> Self {
        let (_, default_masks) = build_siege_castle_barriers();
        let barriers = Arc::new(SharedDynamicBarriers::from_defaults(default_masks));
        Self::new_with_shared(dir, cache, barriers)
    }

    pub(super) fn new_with_shared(
        dir: PathBuf,
        cache: SharedRegionCache,
        barriers: SharedDynamicBarriersHandle,
    ) -> Self {
        let (format, warning) = GeodataFormat::from_env_checked();
        if let Some(msg) = warning {
            eprintln!("{msg}");
        }
        Self::new_with_shared_and_format(dir, cache, barriers, format)
    }

    pub(super) fn new_with_shared_and_format(
        dir: PathBuf,
        cache: SharedRegionCache,
        barriers: SharedDynamicBarriersHandle,
        format: GeodataFormat,
    ) -> Self {
        let mut world = GeodataWorld::new();
        // Static 1-shape / 13-vertex polygon is always within MAX_OBSTACLES_PER_REGION (4096)
        // and MAX_POLYGON_POINTS (256).
        world
            .set_region_obstacles(17, 25, vec![talking_island_obelisk_shape()])
            .expect("register static Talking Island obelisk obstacle");
        let (siege_castles, _) = build_siege_castle_barriers();
        world
            .set_siege_castles(siege_castles)
            .expect("register static castle door barriers");
        if !dir.as_os_str().is_empty() && format != GeodataFormat::L2j {
            let mut l2g2_count = 0usize;
            let mut l2j_count = 0usize;
            if let Ok(rd) = fs::read_dir(&dir) {
                for entry in rd.filter_map(Result::ok) {
                    if let Some(ext) = entry.path().extension() {
                        if ext.eq_ignore_ascii_case("l2g2") {
                            l2g2_count += 1;
                        } else if ext.eq_ignore_ascii_case("l2j") {
                            l2j_count += 1;
                        }
                    }
                }
            }
            eprintln!(
                "geodata: backend={} active (l2g2_files={l2g2_count}, l2j_fallback_files={l2j_count})",
                format.as_str()
            );
        }
        let mut geo = Self {
            dir,
            format,
            world,
            loaded: HashSet::new(),
            missing: HashSet::new(),
            l2g2: L2g2Backend::new(),
            l2g2_loaded: HashSet::new(),
            l2g2_missing: HashSet::new(),
            l2g2_logged_loads: 0,
            l2j_fallback_logged: HashSet::new(),
            shadow_stats: AbShadowStats::default(),
            shadow_logged: 0,
            cache,
            perf: None,
            barriers,
            clan_hall_bit_by_id: HashMap::new(),
            world_door_bit_by_id: HashMap::new(),
            world_door_bits_by_hall: HashMap::new(),
            ch_barriers_synced: false,
            garden_doors_synced: false,
            water_zones: Vec::new(),
        };
        geo.sync_clan_hall_barriers();
        geo.sync_garden_of_eva_barriers();
        geo
    }

    #[inline]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn format(&self) -> GeodataFormat {
        self.format
    }

    #[inline]
    #[allow(dead_code)]
    pub(super) fn shadow_stats(&self) -> &AbShadowStats {
        &self.shadow_stats
    }

    #[allow(dead_code)]
    pub(super) fn register_test_l2g2_region(
        &mut self,
        rx: i32,
        ry: i32,
        region: Arc<L2g2Region>,
    ) {
        self.barriers.insert_l2g2_region(rx, ry, Arc::clone(&region));
        self.l2g2.register_shared_region(rx, ry, region);
        self.l2g2_missing.remove(&(rx, ry));
        self.l2g2_loaded.insert((rx, ry));
    }

    pub(super) fn set_perf_collector(&mut self, perf: SharedPerfCollector) {
        self.perf = Some(perf);
    }

    pub(super) fn shared_barriers(&self) -> SharedDynamicBarriersHandle {
        Arc::clone(&self.barriers)
    }

    pub(super) fn set_siege_mask(&mut self, castle_id: u32, mask: i32) {
        self.barriers.set_siege_mask(castle_id, mask);
    }

    #[cfg(test)]
    pub(super) fn hydrate_clan_hall_barriers(
        &mut self,
        defs: &[ClanHallDoorDef],
        open_by_hall: &HashMap<i64, bool>,
    ) {
        self.hydrate_clan_hall_barriers_with_sepulcher(defs, open_by_hall, &[]);
    }

    pub(super) fn hydrate_clan_hall_barriers_with_sepulcher(
        &mut self,
        defs: &[ClanHallDoorDef],
        open_by_hall: &HashMap<i64, bool>,
        world_doors: &[crate::data_loader::WorldDoorDef],
    ) {
        let (mut groups, bit_by_hall) = build_clan_hall_barriers(defs);
        let mut closed_mask = 0u128;
        for (&hall_id, &bit) in &bit_by_hall {
            let open = open_by_hall.get(&hall_id).copied().unwrap_or(false);
            if !open && bit < 128 {
                closed_mask |= 1u128 << bit;
            }
        }
        let mut world_door_bits = HashMap::new();
        let mut world_door_bits_by_hall: HashMap<i64, Vec<u8>> = HashMap::new();
        for def in world_doors {
            let Some((plane, bounds)) = world_door_plane(def) else {
                continue;
            };
            let Ok(bit) = u8::try_from(groups.len()) else {
                break;
            };
            if bit >= 128 {
                eprintln!("geodata: world door barrier mask saturated at door {}", def.id);
                break;
            }
            groups.push(CastleBarriers {
                bounds,
                doors: vec![plane],
            });
            world_door_bits.insert(def.id, bit);
            let hall_id = super::clan_hall::world_door_clan_hall_id(def.id);
            let open = match hall_id {
                Some(hid) => open_by_hall.get(&hid).copied().unwrap_or(def.open_by_default),
                None => def.open_by_default,
            };
            if let Some(hid) = hall_id {
                world_door_bits_by_hall.entry(hid).or_default().push(bit);
            }
            if !open {
                closed_mask |= 1u128 << bit;
            }
        }
        if let Err(err) = self.world.set_clan_hall_barriers(groups.clone()) {
            eprintln!("geodata: failed to register clan hall barriers: {err}");
            return;
        }
        self.barriers.set_clan_hall_barriers(groups);
        self.barriers.set_clan_hall_closed_mask(closed_mask);
        self.clan_hall_bit_by_id = bit_by_hall;
        self.world_door_bit_by_id = world_door_bits;
        self.world_door_bits_by_hall = world_door_bits_by_hall;
        self.ch_barriers_synced = true;
    }

    pub(super) fn set_sepulcher_door_open(&mut self, door_id: u32, open: bool) {
        self.set_world_door_open(door_id, open);
    }

    pub(super) fn set_world_door_open(&mut self, door_id: u32, open: bool) {
        if let Some(&bit) = self.world_door_bit_by_id.get(&door_id) {
            self.barriers.set_clan_hall_bit(bit, !open);
        }
    }

    #[inline]
    fn sync_clan_hall_barriers(&mut self) {
        if self.ch_barriers_synced {
            return;
        }
        if let Some(halls) = self.barriers.clan_hall_barriers() {
            match self.world.set_clan_hall_barriers(halls.to_vec()) {
                Ok(()) => self.ch_barriers_synced = true,
                Err(err) => eprintln!("geodata: failed to sync clan hall barriers: {err}"),
            }
        }
    }

    pub(super) fn hydrate_garden_of_eva_barriers(&mut self, doors: Vec<[f64; 6]>, closed: bool) {
        if let Err(err) = self.world.set_garden_of_eva_doors(doors.clone()) {
            eprintln!("geodata: failed to register Garden of Eva barriers: {err}");
            return;
        }
        self.barriers.set_garden_doors(doors);
        self.barriers.set_garden_closed(closed);
        self.garden_doors_synced = true;
    }

    #[inline]
    fn sync_garden_of_eva_barriers(&mut self) {
        if self.garden_doors_synced {
            return;
        }
        if let Some(doors) = self.barriers.garden_doors() {
            match self.world.set_garden_of_eva_doors(doors.to_vec()) {
                Ok(()) => self.garden_doors_synced = true,
                Err(err) => eprintln!("geodata: failed to sync Garden of Eva barriers: {err}"),
            }
        }
    }

    pub(super) fn set_garden_closed(&mut self, closed: bool) {
        self.barriers.set_garden_closed(closed);
    }

    pub(super) fn set_clan_hall_door_open(&mut self, hall_id: i64, open: bool) {
        if let Some(&bit) = self.clan_hall_bit_by_id.get(&hall_id) {
            self.barriers.set_clan_hall_bit(bit, !open);
        }
        if let Some(bits) = self.world_door_bits_by_hall.get(&hall_id) {
            for &bit in bits {
                self.barriers.set_clan_hall_bit(bit, !open);
            }
        }
    }

    #[cfg(test)]
    pub(super) fn world_door_barrier_bit(&self, door_id: u32) -> Option<u8> {
        self.world_door_bit_by_id.get(&door_id).copied()
    }

    #[inline]
    fn barrier_snapshot(&mut self) -> (bool, [i32; SIEGE_CASTLE_COUNT], u128) {
        self.sync_clan_hall_barriers();
        self.sync_garden_of_eva_barriers();
        self.barriers.snapshot()
    }

    #[inline]
    fn perf_start(&self) -> Option<Instant> {
        self.perf.as_ref().map(|_| Instant::now())
    }

    #[inline]
    fn record_perf_since(&self, start: Option<Instant>) {
        if let (Some(perf), Some(t0)) = (&self.perf, start) {
            perf.record_geodata_us(elapsed_us(t0));
        }
    }

    pub(super) fn shared_cache(&self) -> SharedRegionCache {
        Arc::clone(&self.cache)
    }

    fn ensure_region(&mut self, rx: i32, ry: i32) -> bool {
        self.ensure_region_inner(rx, ry, true)
    }

    fn ensure_region_inner(&mut self, rx: i32, ry: i32, record_perf: bool) -> bool {
        if !(0..=40).contains(&rx) || !(0..=40).contains(&ry) {
            return false;
        }
        if self.loaded.contains(&(rx, ry)) {
            return true;
        }
        if self.missing.contains(&(rx, ry)) {
            return false;
        }
        let t0 = if record_perf { self.perf_start() } else { None };
        let loaded = if let Some(shared) = self
            .cache
            .lock()
            .ok()
            .and_then(|map| map.get(&(rx, ry)).cloned())
        {
            if self.world.register_shared_region(rx, ry, shared).is_ok() {
                self.loaded.insert((rx, ry));
                self.stamp_water_zones_for_region(rx, ry);
                true
            } else {
                self.missing.insert((rx, ry));
                false
            }
        } else {
            let path = self.dir.join(format!("{rx}_{ry}.l2j"));
            if let Ok(bytes) = fs::read(&path) {
                if let Ok(region) = RegionData::from_l2j_bytes(bytes) {
                    let shared = Arc::new(region);
                    if self
                        .world
                        .register_shared_region(rx, ry, Arc::clone(&shared))
                        .is_ok()
                    {
                        if let Ok(mut map) = self.cache.lock() {
                            map.entry((rx, ry)).or_insert(shared);
                        }
                        self.loaded.insert((rx, ry));
                        self.stamp_water_zones_for_region(rx, ry);
                        true
                    } else {
                        self.missing.insert((rx, ry));
                        false
                    }
                } else {
                    let _ = self.world.register_missing_region(rx, ry);
                    self.missing.insert((rx, ry));
                    false
                }
            } else {
                let _ = self.world.register_missing_region(rx, ry);
                self.missing.insert((rx, ry));
                false
            }
        };
        if record_perf {
            self.record_perf_since(t0);
        }
        loaded
    }

    #[allow(dead_code)]
    fn ensure_l2g2_region(&mut self, rx: i32, ry: i32) -> bool {
        self.ensure_l2g2_region_inner(rx, ry, true)
    }

    fn ensure_l2g2_region_inner(&mut self, rx: i32, ry: i32, record_perf: bool) -> bool {
        if !(0..=40).contains(&rx) || !(0..=40).contains(&ry) {
            return false;
        }
        if self.l2g2_loaded.contains(&(rx, ry)) {
            return true;
        }
        if self.l2g2_missing.contains(&(rx, ry)) {
            return false;
        }
        let t0 = if record_perf { self.perf_start() } else { None };
        let loaded = if let Some(shared) = self.barriers.get_l2g2_region(rx, ry) {
            self.l2g2.register_shared_region(rx, ry, shared);
            self.l2g2_loaded.insert((rx, ry));
            true
        } else if self.dir.as_os_str().is_empty() {
            self.l2g2.register_missing_region(rx, ry);
            self.l2g2_missing.insert((rx, ry));
            false
        } else {
            let path = self.dir.join(format!("{rx}_{ry}.l2g2"));
            if !path.is_file() {
                self.l2g2.register_missing_region(rx, ry);
                self.l2g2_missing.insert((rx, ry));
                false
            } else {
                match L2g2Region::from_file(&path) {
                    Ok(region) => {
                        let ram = region.ram_bytes();
                        let has_nm = region.navmesh().is_some();
                        let shared = Arc::new(region);
                        self.barriers
                            .insert_l2g2_region(rx, ry, Arc::clone(&shared));
                        self.l2g2.register_shared_region(rx, ry, shared);
                        self.l2g2_loaded.insert((rx, ry));
                        if self.l2g2_logged_loads < L2G2_LOAD_LOG_CAP {
                            self.l2g2_logged_loads += 1;
                            eprintln!(
                                "geodata: loaded {rx}_{ry}.l2g2 (ram={ram}B, navmesh={has_nm})"
                            );
                        }
                        true
                    }
                    Err(err) => {
                        eprintln!("geodata: failed to load {rx}_{ry}.l2g2: {err}");
                        self.l2g2.register_missing_region(rx, ry);
                        self.l2g2_missing.insert((rx, ry));
                        false
                    }
                }
            }
        };
        if record_perf {
            self.record_perf_since(t0);
        }
        loaded
    }

    /// Resolves the active backend for region `(rx, ry)` with per-region `.l2g2`
    /// preference and `.l2j` fallback in `L2g2` mode.
    /// Returns `Some(true)` for `.l2g2` (`geodata_new`), `Some(false)` for `.l2j`
    /// (`geodata_old`), or `None` when neither exists on disk.
    fn ensure_hybrid_region(&mut self, rx: i32, ry: i32) -> Option<bool> {
        if self.format != GeodataFormat::L2g2 {
            return self.ensure_region_inner(rx, ry, false).then_some(false);
        }
        if self.ensure_l2g2_region_inner(rx, ry, false) {
            return Some(true);
        }
        if self.ensure_region_inner(rx, ry, false) {
            if self.l2j_fallback_logged.len() < L2G2_LOAD_LOG_CAP
                && self.l2j_fallback_logged.insert((rx, ry))
            {
                eprintln!("geodata: hybrid fallback {rx}_{ry}.l2j (geodata_old)");
            }
            return Some(false);
        }
        None
    }

    fn ensure_hybrid_regions_along(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
    ) -> bool {
        let mut all_loaded = true;
        let mut prev: Option<(i32, i32)> = None;
        for (rx, ry, _, _) in collect_crossed_regions(
            f64::from(from.0),
            f64::from(from.1),
            f64::from(to.0),
            f64::from(to.1),
        ) {
            if let Some((prx, pry)) = prev
                && rx != prx
                && ry != pry
            {
                let a = self.ensure_hybrid_region(prx, ry).is_some();
                let b = self.ensure_hybrid_region(rx, pry).is_some();
                if !a && !b {
                    all_loaded = false;
                }
            }
            if self.ensure_hybrid_region(rx, ry).is_none() {
                all_loaded = false;
            }
            prev = Some((rx, ry));
        }
        all_loaded
    }

    fn ensure_l2g2_regions_along(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
    ) -> bool {
        let mut all_loaded = true;
        let mut prev: Option<(i32, i32)> = None;
        for (rx, ry, _, _) in collect_crossed_regions(
            f64::from(from.0),
            f64::from(from.1),
            f64::from(to.0),
            f64::from(to.1),
        ) {
            if let Some((prx, pry)) = prev
                && rx != prx
                && ry != pry
            {
                // Ensure both cardinal corner neighbors so cardinal-only
                // multi-region stitching can bridge exact diagonal corner crossings.
                let a = self.ensure_l2g2_region_inner(prx, ry, false);
                let b = self.ensure_l2g2_region_inner(rx, pry, false);
                if !a && !b {
                    all_loaded = false;
                }
            }
            if !self.ensure_l2g2_region_inner(rx, ry, false) {
                all_loaded = false;
            }
            prev = Some((rx, ry));
        }
        all_loaded
    }

    /// In `L2g2` hybrid mode, loads `{rx}_{ry}.l2j` ONLY when `{rx}_{ry}.l2g2`
    /// is absent so `.l2j` fallback data never pollutes `.l2g2`-owned regions.
    fn ensure_l2j_fallback_only(&mut self, rx: i32, ry: i32) -> bool {
        if self.format == GeodataFormat::L2g2 && self.ensure_l2g2_region_inner(rx, ry, false) {
            return false;
        }
        self.ensure_region_inner(rx, ry, false)
    }

    /// Ensures the active backend region covering `(x, y)` is loaded before water queries.
    pub(super) fn ensure_water_region_for(&mut self, x: i32, y: i32) {
        let rx = l2_geodata_core::region_x_of(x);
        let ry = l2_geodata_core::region_y_of(y);
        let _ = self.ensure_hybrid_region(rx, ry);
    }

    /// Lazy-loading variant of [`Self::has_l2g2_water_volumes`] for `&mut self` callers.
    #[allow(dead_code)]
    pub(super) fn has_l2g2_water_volumes_lazy(&mut self, x: i32, y: i32) -> bool {
        if self.format != GeodataFormat::L2g2 {
            return false;
        }
        let rx = l2_geodata_core::region_x_of(x);
        let ry = l2_geodata_core::region_y_of(y);
        let _ = self.ensure_l2g2_region_inner(rx, ry, false);
        self.has_l2g2_water_volumes(x, y)
    }

    /// Returns `true` if the region covering `(x, y)` currently has a loaded `.l2g2`
    /// region with an `RWV1` water-volume section (`0x0004`).
    pub(super) fn has_l2g2_water_volumes(&self, x: i32, y: i32) -> bool {
        if self.format != GeodataFormat::L2g2 {
            return false;
        }
        let rx = l2_geodata_core::region_x_of(x);
        let ry = l2_geodata_core::region_y_of(y);
        self.l2g2
            .get_region(rx, ry)
            .is_some_and(|r| r.water_volumes().is_some())
    }

    /// Returns `true` when this instance is configured in hybrid `.l2g2` mode.
    pub(super) fn uses_l2g2_format(&self) -> bool {
        self.format == GeodataFormat::L2g2
    }

    /// Queries the `.l2g2` `RWV1` water surface height in server coordinates
    /// (`raw_z + SERVER_Z_OFFSET`) when the region covering `(x, y)` is loaded with `RWV1`.
    #[cfg(test)]
    pub(super) fn l2g2_water_surface_height(&self, x: i32, y: i32, z: i32) -> Option<f64> {
        self.l2g2_water_surface_height_with_band(x, y, z, 0.0)
    }

    /// Queries the `.l2g2` `RWV1` water surface height in server coordinates
    /// (`raw_z + SERVER_Z_OFFSET`) with an upward surface-band tolerance, returning
    /// the true surface height (never expanded by `surface_band`).
    pub(super) fn l2g2_water_surface_height_with_band(
        &self,
        x: i32,
        y: i32,
        z: i32,
        surface_band: f32,
    ) -> Option<f64> {
        if self.format != GeodataFormat::L2g2 {
            return None;
        }
        let rx = l2_geodata_core::region_x_of(x);
        let ry = l2_geodata_core::region_y_of(y);
        let region = self.l2g2.get_region(rx, ry)?;
        let z_raw = z as f32 - l2_geodata_core::SERVER_Z_OFFSET;
        let (_bottom_raw, surface_raw) = region
            .water_volumes()?
            .water_volume_at_with_band(x as f32, y as f32, z_raw, surface_band)?;
        Some(f64::from(surface_raw + l2_geodata_core::SERVER_Z_OFFSET))
    }

    /// Queries the `.l2g2` `RWV1` water column in server coordinates for region `(x, y, z)`.
    /// Returns `None` on pure `.l2j` mode, `.l2j` fallback regions, or when no `RWV1` volume matches.
    pub(super) fn water_column(
        &mut self,
        x: i32,
        y: i32,
        z: i32,
    ) -> Option<l2_geodata_core::WaterColumn> {
        if self.format != GeodataFormat::L2g2 {
            return None;
        }
        self.ensure_water_region_for(x, y);
        self.l2g2.water_column_server(x, y, z)
    }

    /// Returns `true` when `(x, y)` is covered by a loaded `.l2g2` region containing `RNM1`.
    pub(super) fn has_l2g2_navmesh(&mut self, x: i32, y: i32) -> bool {
        if self.format != GeodataFormat::L2g2 {
            return false;
        }
        let rx = l2_geodata_core::region_x_of(x);
        let ry = l2_geodata_core::region_y_of(y);
        matches!(self.ensure_hybrid_region(rx, ry), Some(true))
            && self
                .l2g2
                .get_region(rx, ry)
                .is_some_and(|r| r.navmesh().is_some())
    }

    /// Returns `true` when any active dynamic door barrier blocks the 3D segment `(from -> to)`.
    pub(super) fn dynamic_barriers_block_segment(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
    ) -> bool {
        let (garden_closed, siege_masks, clan_hall_closed_mask) = self.barrier_snapshot();
        let barriers = DynamicBarriers {
            garden_closed,
            siege_masks: &siege_masks,
            clan_hall_closed_mask,
        };
        self.world.dynamic_barriers_block_segment(
            f64::from(from.0),
            f64::from(from.1),
            f64::from(from.2),
            f64::from(to.0),
            f64::from(to.1),
            f64::from(to.2),
            barriers,
            false,
        )
    }

    /// Validates a bounded coastal `NO_POLY` drop (`<= 48u` horizontal, `<= 160u` vertical)
    /// into an `RWV1` water volume via crest-aware `sphere_cast(r=16)` and 3D dynamic barriers.
    pub(super) fn check_coastal_no_poly_drop(
        &mut self,
        shelf_start: (i32, i32, i32),
        edge_wet: (i32, i32),
        dst: (i32, i32),
        entry_sh_server: f64,
    ) -> Option<(i32, i32)> {
        if self.format != GeodataFormat::L2g2 {
            return None;
        }
        let _ = self.ensure_hybrid_regions_along(
            shelf_start,
            (dst.0, dst.1, entry_sh_server.round() as i32),
        );
        let (garden_closed, siege_masks, clan_hall_closed_mask) = self.barrier_snapshot();
        let barriers = DynamicBarriers {
            garden_closed,
            siege_masks: &siege_masks,
            clan_hall_closed_mask,
        };
        self.l2g2.check_coastal_no_poly_drop(
            shelf_start,
            edge_wet,
            dst,
            entry_sh_server,
            &self.world,
            barriers,
        )
    }

    /// Probes a short forward step from water onto walkable dry ground/dock strictly
    /// above the starting `RWV1` water surface (excluding virtual obstacles).
    pub(super) fn forward_dock_probe(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        max_probe_dist: f32,
    ) -> Option<(i32, i32, i32)> {
        if self.format != GeodataFormat::L2g2 {
            return None;
        }
        let _ = self.ensure_hybrid_regions_along(from, to);
        let hit = self
            .l2g2
            .forward_dock_probe_server(from, to, max_probe_dist)?;
        (!self.world.is_in_virtual_obstacle(hit.0, hit.1)).then_some(hit)
    }

    /// Traces a 3D wyvern flight step through `STATIC_LOS_BVH`, 3D dynamic barriers,
    /// and `RWV1` water-skim clamping via `PM_SlideMove`.
    ///
    /// Returns `None` only in pure `.l2j`/`AbShadow` mode. In `L2g2` mode:
    /// - When every crossed region is `.l2g2`, delegates directly to
    ///   `L2g2Backend::slide_move_wyvern_server`.
    /// - When the start region is truly missing (neither `.l2g2` nor `.l2j`), or any
    ///   crossed region is missing while `fail_closed_missing_regions()` is enabled,
    ///   fails closed with `WyvernDenyReason::MissingRegion`.
    /// - Across hybrid `.l2g2 <-> .l2j` or loaded `.l2j` fallback regions, enforces
    ///   3D dynamic barriers, sweeps every `.l2g2` sub-segment through
    ///   `slide_move_wyvern_server` (preserving `.l2g2` walls/`RWV1` water-skim), and
    ///   enforces `.l2j` ceiling and static-water skim checks on `.l2j` sub-segments.
    pub(super) fn slide_move_wyvern(
        &mut self,
        start: (i32, i32, i32),
        end: (i32, i32, i32),
        radius: f32,
    ) -> Option<l2_geodata_core::WyvernFlightResult> {
        if self.format != GeodataFormat::L2g2 {
            return None;
        }
        let t0 = self.perf_start();
        let start_f = [start.0 as f32, start.1 as f32, start.2 as f32];
        let fail_closed = self.world.fail_closed_missing_regions();
        let (garden_closed, siege_masks, clan_hall_closed_mask) = self.barrier_snapshot();
        let barriers = DynamicBarriers {
            garden_closed,
            siege_masks: &siege_masks,
            clan_hall_closed_mask,
        };
        let crossed = collect_crossed_regions(
            f64::from(start.0),
            f64::from(start.1),
            f64::from(end.0),
            f64::from(end.1),
        );
        let mut modes: Vec<(i32, i32, f64, f64, Option<bool>)> = Vec::with_capacity(crossed.len());
        let mut any_l2g2 = false;
        let mut any_l2j = false;
        let mut any_missing = false;
        for (rx, ry, s0, s1) in crossed {
            let mode = self.ensure_hybrid_region(rx, ry);
            match mode {
                Some(true) => any_l2g2 = true,
                Some(false) => any_l2j = true,
                None => any_missing = true,
            }
            modes.push((rx, ry, s0, s1, mode));
        }
        let start_mode = modes.first().and_then(|m| m.4);
        let res = if any_l2g2 && !any_l2j && !any_missing {
            self.l2g2
                .slide_move_wyvern_server(start, end, radius, &self.world, barriers)
        } else if start_mode.is_none() || (any_missing && fail_closed) {
            l2_geodata_core::WyvernFlightResult {
                end: start_f,
                blocked: true,
                bumped_planes: 0,
                hit_water_skim: false,
                denied_reason: Some(l2_geodata_core::WyvernDenyReason::MissingRegion),
            }
        } else {
            self.hybrid_slide_move_wyvern_inner(start, end, radius, &modes, barriers)
        };
        self.record_perf_since(t0);
        Some(res)
    }

    fn hybrid_slide_move_wyvern_inner(
        &self,
        start: (i32, i32, i32),
        end: (i32, i32, i32),
        radius: f32,
        modes: &[(i32, i32, f64, f64, Option<bool>)],
        barriers: DynamicBarriers<'_>,
    ) -> l2_geodata_core::WyvernFlightResult {
        let start_f = [start.0 as f32, start.1 as f32, start.2 as f32];
        if !radius.is_finite() || radius < 0.0 {
            return l2_geodata_core::WyvernFlightResult {
                end: start_f,
                blocked: true,
                bumped_planes: 0,
                hit_water_skim: false,
                denied_reason: Some(l2_geodata_core::WyvernDenyReason::InvalidInput),
            };
        }
        if self.world.dynamic_barriers_block_segment(
            f64::from(start.0),
            f64::from(start.1),
            f64::from(start.2),
            f64::from(end.0),
            f64::from(end.1),
            f64::from(end.2),
            barriers,
            false,
        ) {
            return l2_geodata_core::WyvernFlightResult {
                end: start_f,
                blocked: true,
                bumped_planes: 0,
                hit_water_skim: false,
                denied_reason: Some(l2_geodata_core::WyvernDenyReason::DynamicBarrier),
            };
        }
        let clamp_to_region = |pt: (i32, i32, i32), rx: i32, ry: i32| -> (i32, i32, i32) {
            let rx_min = (rx - l2_geodata_core::REGION_OFFSET_X) * 32_768;
            let ry_min = (ry - l2_geodata_core::REGION_OFFSET_Y) * 32_768;
            (
                pt.0.clamp(rx_min, rx_min + 32_767),
                pt.1.clamp(ry_min, ry_min + 32_767),
                pt.2,
            )
        };
        let lerp_pt = |t: f64| -> (i32, i32, i32) {
            (
                (f64::from(start.0) + f64::from(end.0 - start.0) * t).round() as i32,
                (f64::from(start.1) + f64::from(end.1 - start.1) * t).round() as i32,
                (f64::from(start.2) + f64::from(end.2 - start.2) * t).round() as i32,
            )
        };
        let skim_clearance = radius.max(l2_geodata_core::WYVERN_WATER_SKIM_CLEARANCE_U);
        let ceil = l2_geodata_core::WYVERN_MIN_FLY_CEILING_U.round() as i32;
        let mut last_safe = start;
        let mut bumped_planes = 0u8;
        let mut hit_water_skim = false;

        for (i, &(rx, ry, t0, t1, mode)) in modes.iter().enumerate() {
            let raw_s = if i == 0 { start } else { lerp_pt(t0) };
            let raw_e = if i + 1 == modes.len() { end } else { lerp_pt(t1) };
            let sub_start = clamp_to_region(raw_s, rx, ry);
            let sub_end = clamp_to_region(raw_e, rx, ry);

            match mode {
                Some(true) => {
                    let sub_res = self.l2g2.slide_move_wyvern_server(
                        sub_start,
                        sub_end,
                        radius,
                        &self.world,
                        barriers,
                    );
                    bumped_planes = bumped_planes.saturating_add(sub_res.bumped_planes);
                    hit_water_skim |= sub_res.hit_water_skim;
                    if let Some(reason) = sub_res.denied_reason {
                        let out_end = if i == 0 {
                            sub_res.end
                        } else {
                            [last_safe.0 as f32, last_safe.1 as f32, last_safe.2 as f32]
                        };
                        return l2_geodata_core::WyvernFlightResult {
                            end: out_end,
                            blocked: true,
                            bumped_planes,
                            hit_water_skim,
                            denied_reason: Some(reason),
                        };
                    }
                    if sub_res.blocked {
                        return l2_geodata_core::WyvernFlightResult {
                            end: sub_res.end,
                            blocked: true,
                            bumped_planes,
                            hit_water_skim,
                            denied_reason: None,
                        };
                    }
                    last_safe = sub_end;
                }
                Some(false) => {
                    if let Some(res) =
                        self.l2j_static_water_skim(sub_start, sub_end, skim_clearance, bumped_planes)
                    {
                        return res;
                    }
                    if i + 1 == modes.len()
                        && self
                            .world
                            .has_ceiling_within(sub_end.0, sub_end.1, sub_end.2, ceil)
                            == Some(true)
                    {
                        return l2_geodata_core::WyvernFlightResult {
                            end: [last_safe.0 as f32, last_safe.1 as f32, last_safe.2 as f32],
                            blocked: true,
                            bumped_planes,
                            hit_water_skim,
                            denied_reason: Some(l2_geodata_core::WyvernDenyReason::SkyOccluded),
                        };
                    }
                    last_safe = sub_end;
                }
                None => {
                    last_safe = sub_end;
                }
            }
        }
        l2_geodata_core::WyvernFlightResult {
            end: [end.0 as f32, end.1 as f32, end.2 as f32],
            blocked: false,
            bumped_planes,
            hit_water_skim,
            denied_reason: None,
        }
    }

    fn l2j_static_water_skim(
        &self,
        sub_start: (i32, i32, i32),
        sub_end: (i32, i32, i32),
        skim_clearance: f32,
        bumped_planes: u8,
    ) -> Option<l2_geodata_core::WyvernFlightResult> {
        let p0 = [sub_start.0 as f32, sub_start.1 as f32, sub_start.2 as f32];
        let p1 = [sub_end.0 as f32, sub_end.1 as f32, sub_end.2 as f32];
        let d = [p1[0] - p0[0], p1[1] - p0[1], p1[2] - p0[2]];
        let seg_len = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
        let steps = ((seg_len / 64.0).ceil() as usize).clamp(1, 256);
        let dry_above = |x: i32, y: i32, z: i32, max_z: f32| {
            self.world.floor_z(x, y, z).is_some_and(|fz| {
                let fz_f = f64::from(fz);
                let surf = f64::from(max_z);
                fz_f > surf && fz_f - surf <= l2_geodata_core::DRY_GROUND_ABOVE_WATER_MAX_Z
            })
        };
        for s in 0..=steps {
            let t = s as f32 / steps as f32;
            let px = (p0[0] + d[0] * t).round() as i32;
            let py = (p0[1] + d[1] * t).round() as i32;
            let pz = (p0[2] + d[2] * t).round() as i32;
            let Some((min_z, max_z)) = self.world.static_water_bounds_at(px, py) else {
                continue;
            };
            let surf = f32::from(max_z);
            if dry_above(px, py, pz, surf) {
                continue;
            }
            let skim_z = surf + skim_clearance;
            if s == 0 && p0[2] <= surf && pz >= i32::from(min_z) && !dry_above(px, py, pz, surf) {
                return Some(l2_geodata_core::WyvernFlightResult {
                    end: p0,
                    blocked: true,
                    bumped_planes,
                    hit_water_skim: true,
                    denied_reason: Some(l2_geodata_core::WyvernDenyReason::WaterSubmerged),
                });
            }
            if p0[2] <= skim_z && d[2] < -1e-4 {
                return Some(l2_geodata_core::WyvernFlightResult {
                    end: p0,
                    blocked: true,
                    bumped_planes: bumped_planes.saturating_add(1),
                    hit_water_skim: true,
                    denied_reason: None,
                });
            }
            if p0[2] > skim_z && p1[2] < skim_z {
                let t_hit = ((p0[2] - skim_z) / (p0[2] - p1[2])).clamp(0.0, 1.0);
                return Some(l2_geodata_core::WyvernFlightResult {
                    end: [
                        p0[0] + d[0] * t_hit,
                        p0[1] + d[1] * t_hit,
                        skim_z,
                    ],
                    blocked: true,
                    bumped_planes: bumped_planes.saturating_add(1),
                    hit_water_skim: true,
                    denied_reason: None,
                });
            }
        }
        None
    }

    /// Queries honest `RNM1` `SkyOccluded` flag near `(x, y, z)` when available.
    #[allow(dead_code)]
    pub(super) fn is_sky_occluded(&mut self, x: i32, y: i32, z: i32) -> Option<bool> {
        if self.format != GeodataFormat::L2g2 {
            return None;
        }
        let rx = l2_geodata_core::region_x_of(x);
        let ry = l2_geodata_core::region_y_of(y);
        let _ = self.ensure_hybrid_region(rx, ry);
        self.l2g2.is_sky_occluded_server(x, y, z)
    }

    /// Returns `true` when wyvern flight/mounting is permitted at `(x, y, z)`.
    ///
    /// In `L2g2` mode, delegates to `L2g2Backend::can_fly_at_server` for `.l2g2` and
    /// missing regions (preserving `fail_closed_missing_regions`), and checks
    /// `has_ceiling_within(WYVERN_MIN_FLY_CEILING_U)` on `.l2j` fallback regions.
    /// In pure `.l2j` mode, checks ceiling on loaded regions and fails open when
    /// no region file is loaded (matching legacy `.l2j` behavior).
    pub(super) fn can_fly_at(&mut self, x: i32, y: i32, z: i32) -> bool {
        let rx = l2_geodata_core::region_x_of(x);
        let ry = l2_geodata_core::region_y_of(y);
        let ceil = l2_geodata_core::WYVERN_MIN_FLY_CEILING_U.round() as i32;
        match self.format {
            GeodataFormat::L2g2 => match self.ensure_hybrid_region(rx, ry) {
                Some(true) | None => self.l2g2.can_fly_at_server(x, y, z),
                Some(false) => !self.world.has_ceiling_within(x, y, z, ceil).unwrap_or(false),
            },
            GeodataFormat::L2j | GeodataFormat::AbShadow => {
                if !self.ensure_region_inner(rx, ry, false) {
                    return true;
                }
                !self.world.has_ceiling_within(x, y, z, ceil).unwrap_or(false)
            }
        }
    }

    /// Casts a downward ray from `(x, y, z)` up to `max_drop` units to locate an
    /// upward-facing landing surface (`normal[2] > 0.5` on `.l2g2`; `floor_z <= z`
    /// within `max_drop` on `.l2j`).
    #[allow(dead_code)]
    pub(super) fn ground_z_raycast(
        &mut self,
        x: i32,
        y: i32,
        z: i32,
        max_drop: f32,
    ) -> Option<i32> {
        if !max_drop.is_finite() || max_drop <= 0.0 {
            return None;
        }
        let t0 = self.perf_start();
        let rx = l2_geodata_core::region_x_of(x);
        let ry = l2_geodata_core::region_y_of(y);
        let out = match self.format {
            GeodataFormat::L2g2 => match self.ensure_hybrid_region(rx, ry) {
                Some(true) => self
                    .l2g2
                    .ground_z_raycast_server(x, y, z, max_drop)
                    .and_then(|(gz, _)| {
                        let gz_f = f64::from(gz);
                        gz_f.is_finite().then(|| {
                            gz_f.round()
                                .clamp(f64::from(i32::MIN), f64::from(i32::MAX))
                                as i32
                        })
                    }),
                Some(false) => self
                    .world
                    .floor_z(x, y, z)
                    .filter(|&fz| fz <= z && f64::from(z) - f64::from(fz) <= f64::from(max_drop)),
                None => None,
            },
            GeodataFormat::L2j | GeodataFormat::AbShadow => {
                if !self.ensure_region_inner(rx, ry, false) {
                    None
                } else {
                    self.world
                        .floor_z(x, y, z)
                        .filter(|&fz| fz <= z && f64::from(z) - f64::from(fz) <= f64::from(max_drop))
                }
            }
        };
        self.record_perf_since(t0);
        out
    }

    /// Returns the floor Z of an already-loaded `.l2j` region at `(x, y, z)`
    /// without triggering disk loads.
    pub(super) fn loaded_l2j_floor_z(&self, x: i32, y: i32, z: i32) -> Option<i32> {
        self.world.floor_z(x, y, z)
    }

    fn record_shadow_mismatch(
        &mut self,
        op: ShadowOp,
        from: (i32, i32, i32),
        to: Option<(i32, i32, i32)>,
        l2j: String,
        l2g2: String,
    ) {
        if self.shadow_logged < SHADOW_LOG_CAP {
            self.shadow_logged += 1;
            eprintln!(
                "geodata: ab-shadow mismatch #{}: op={} from={from:?} to={to:?} l2j={l2j} l2g2={l2g2}",
                self.shadow_logged,
                op.as_str()
            );
        }
        self.shadow_stats.record_mismatch(ShadowMismatchSample {
            op,
            from,
            to,
            l2j,
            l2g2,
        });
    }

    /// Returns `true` when `(x, y)` lies inside any registered virtual obstacle
    /// without forcing any disk load.
    pub(super) fn is_in_virtual_obstacle(&self, x: i32, y: i32) -> bool {
        self.world.is_in_virtual_obstacle(x, y)
    }

    /// Returns any regions marked missing/unreadable since the previous call
    /// (recording them in `reported` so each failed file is sent only once).
    /// In `L2g2` hybrid mode, a region is only reported missing when BOTH
    /// `.l2g2` and `.l2j` fallback are absent.
    #[cfg_attr(not(feature = "bots"), allow(dead_code))]
    pub(super) fn drain_new_missing_regions(
        &self,
        reported: &mut HashSet<(i32, i32)>,
    ) -> Vec<(i32, i32)> {
        let mut out = Vec::new();
        match self.format {
            GeodataFormat::L2g2 => {
                for &key in &self.l2g2_missing {
                    if self.missing.contains(&key) && !self.loaded.contains(&key) && reported.insert(key) {
                        out.push(key);
                    }
                }
            }
            GeodataFormat::L2j | GeodataFormat::AbShadow => {
                for &key in &self.missing {
                    if reported.insert(key) {
                        out.push(key);
                    }
                }
            }
        }
        out
    }

    /// Returns `true` when `(x, y, z)` is a safe walkable stand point:
    /// - Rejects any virtual obstacle registered on `GeodataWorld`.
    /// - When the region is missing (no geodata files) or a cell has zero
    ///   layers / truncated data, gracefully returns `true`.
    /// - When a layer is present, rejects cliff-mismatched floors
    ///   (`floor_z.abs_diff(z) > 128`) and closed cells (`nswe == 0`).
    pub(super) fn is_walkable_stand_point(&mut self, x: i32, y: i32, z: i32) -> bool {
        self.is_walkable_stand_point_with_z_diff(x, y, z, 128)
    }

    /// Variant of [`Self::is_walkable_stand_point`] with a caller-supplied
    /// maximum floor Z difference (pass `u32::MAX` inside water volumes where
    /// depth routinely exceeds 128 units while still rejecting `nswe == 0` walls
    /// and virtual obstacles).
    pub(super) fn is_walkable_stand_point_with_z_diff(
        &mut self,
        x: i32,
        y: i32,
        z: i32,
        max_z_diff: u32,
    ) -> bool {
        let rx = l2_geodata_core::region_x_of(x);
        let ry = l2_geodata_core::region_y_of(y);
        match self.format {
            GeodataFormat::L2g2 => match self.ensure_hybrid_region(rx, ry) {
                Some(true) => self
                    .l2g2
                    .stand_point_walkable(x, y, z, max_z_diff, &self.world)
                    .unwrap_or(true),
                Some(false) => self
                    .world
                    .stand_point_walkable(x, y, z, max_z_diff)
                    .unwrap_or(true),
                None => !self.world.is_in_virtual_obstacle(x, y),
            },
            GeodataFormat::L2j | GeodataFormat::AbShadow => {
                let _ = self.ensure_region(rx, ry);
                self.world
                    .stand_point_walkable(x, y, z, max_z_diff)
                    .unwrap_or(true)
            }
        }
    }

    /// Returns `true` when the geodata region covering world `(x, y)` is loaded
    /// on disk (or injected in tests) in either `.l2g2` or `.l2j` fallback form.
    pub(super) fn has_region_for(&mut self, x: i32, y: i32) -> bool {
        let rx = l2_geodata_core::region_x_of(x);
        let ry = l2_geodata_core::region_y_of(y);
        match self.format {
            GeodataFormat::L2g2 => match self.ensure_hybrid_region(rx, ry) {
                Some(true) => self.l2g2.has_loaded_region(x, y),
                Some(false) => self.world.has_loaded_region(x, y),
                None => false,
            },
            GeodataFormat::L2j | GeodataFormat::AbShadow => {
                self.ensure_region(rx, ry) && self.world.has_loaded_region(x, y)
            }
        }
    }

    /// Returns the nearest geodata floor Z at world `(x, y, z)` in server standing
    /// coordinates, lazy-loading `.l2g2` first and falling back per-region to `.l2j`.
    pub(super) fn floor_z(&mut self, x: i32, y: i32, z: i32) -> Option<i32> {
        let t0 = self.perf_start();
        let rx = l2_geodata_core::region_x_of(x);
        let ry = l2_geodata_core::region_y_of(y);
        let out = match self.format {
            GeodataFormat::L2g2 => match self.ensure_hybrid_region(rx, ry) {
                Some(true) => self.l2g2.floor_z(x, y, z),
                Some(false) => self.world.floor_z(x, y, z),
                None => None,
            },
            GeodataFormat::L2j => {
                if !self.ensure_region_inner(rx, ry, false) {
                    None
                } else {
                    self.world.floor_z(x, y, z)
                }
            }
            GeodataFormat::AbShadow => {
                let l2j_out = if !self.ensure_region_inner(rx, ry, false) {
                    None
                } else {
                    self.world.floor_z(x, y, z)
                };
                if self.ensure_l2g2_region_inner(rx, ry, false) {
                    let l2g2_out = self.l2g2.floor_z(x, y, z);
                    self.shadow_stats.record_check();
                    if l2j_out != l2g2_out {
                        self.record_shadow_mismatch(
                            ShadowOp::FloorZ,
                            (x, y, z),
                            None,
                            format!("{l2j_out:?}"),
                            format!("{l2g2_out:?}"),
                        );
                    }
                }
                l2j_out
            }
        };
        self.record_perf_since(t0);
        out
    }

    /// Returns `Some(true)` if any geodata layer/mesh surface at `(x, y)` lies
    /// strictly above `z` within `clearance` units (inclusive), `Some(false)` when
    /// loaded and open sky, or `None` when the region is unloaded/missing.
    pub(super) fn has_ceiling_within(
        &mut self,
        x: i32,
        y: i32,
        z: i32,
        clearance: i32,
    ) -> Option<bool> {
        let t0 = self.perf_start();
        let rx = l2_geodata_core::region_x_of(x);
        let ry = l2_geodata_core::region_y_of(y);
        let out = match self.format {
            GeodataFormat::L2g2 => match self.ensure_hybrid_region(rx, ry) {
                Some(true) => self.l2g2.has_ceiling_within(x, y, z, clearance),
                Some(false) => self.world.has_ceiling_within(x, y, z, clearance),
                None => None,
            },
            GeodataFormat::L2j => {
                if !self.ensure_region_inner(rx, ry, false) {
                    None
                } else {
                    self.world.has_ceiling_within(x, y, z, clearance)
                }
            }
            GeodataFormat::AbShadow => {
                let l2j_out = if !self.ensure_region_inner(rx, ry, false) {
                    None
                } else {
                    self.world.has_ceiling_within(x, y, z, clearance)
                };
                if self.ensure_l2g2_region_inner(rx, ry, false) {
                    let l2g2_out = self.l2g2.has_ceiling_within(x, y, z, clearance);
                    self.shadow_stats.record_check();
                    if l2j_out != l2g2_out {
                        self.record_shadow_mismatch(
                            ShadowOp::CeilingWithin,
                            (x, y, z),
                            None,
                            format!("{l2j_out:?}"),
                            format!("{l2g2_out:?}"),
                        );
                    }
                }
                l2j_out
            }
        };
        self.record_perf_since(t0);
        out
    }

    /// Evaluates safe wyvern dismount landing in server standing coordinates
    /// using default clearance (`46u`) and search radius (`640u`).
    #[allow(dead_code)]
    pub(super) fn safe_dismount_landing(&mut self, x: i32, y: i32, z: i32) -> DismountOutcome {
        self.safe_dismount_landing_with(
            x,
            y,
            z,
            L2G2_MIN_WALK_CLEARANCE,
            L2G2_DISMOUNT_SEARCH_RADIUS,
        )
    }

    /// Evaluates safe wyvern dismount landing in server standing coordinates
    /// with explicit vertical clearance and horizontal relocation radius.
    pub(super) fn safe_dismount_landing_with(
        &mut self,
        x: i32,
        y: i32,
        z: i32,
        min_clearance: f32,
        search_radius: f32,
    ) -> DismountOutcome {
        let t0 = self.perf_start();
        let rx = l2_geodata_core::region_x_of(x);
        let ry = l2_geodata_core::region_y_of(y);
        let outcome = match self.format {
            GeodataFormat::L2g2 => match self.ensure_hybrid_region(rx, ry) {
                Some(true) => self.l2g2.safe_dismount_landing(
                    x,
                    y,
                    z,
                    min_clearance,
                    search_radius,
                    &self.world,
                ),
                Some(false) | None => LegacyL2jBackend::new(&mut self.world)
                    .safe_dismount_landing(x, y, z, min_clearance, search_radius),
            },
            GeodataFormat::L2j | GeodataFormat::AbShadow => {
                let _ = self.ensure_region_inner(rx, ry, false);
                LegacyL2jBackend::new(&mut self.world).safe_dismount_landing(
                    x,
                    y,
                    z,
                    min_clearance,
                    search_radius,
                )
            }
        };
        self.record_perf_since(t0);
        outcome
    }

    /// Snaps a waypoint to the nearest walkable stand point outside virtual
    /// obstacles (probing cardinal/diagonal rings `32..=128u`). In `L2g2` mode,
    /// uses `.l2g2` NavMesh search when the origin region is `.l2g2`, and falls
    /// back per-region to `.l2j` ring probing (consulting `.l2g2` for any loaded
    /// `.l2g2` neighbor cell).
    pub(super) fn nearest_walkable_point(
        &mut self,
        x: i32,
        y: i32,
        z: i32,
    ) -> Option<(i32, i32, i32)> {
        let origin_mode = if self.format == GeodataFormat::L2g2 {
            let rx = l2_geodata_core::region_x_of(x);
            let ry = l2_geodata_core::region_y_of(y);
            self.ensure_hybrid_region(rx, ry)
        } else {
            let rx = l2_geodata_core::region_x_of(x);
            let ry = l2_geodata_core::region_y_of(y);
            self.ensure_region(rx, ry).then_some(false)
        };
        if origin_mode == Some(true) {
            return self
                .l2g2
                .nearest_walkable_point(x, y, z, 256.0, &self.world);
        }
        let origin_loaded = origin_mode == Some(false) && self.world.has_loaded_region(x, y);
        let in_virtual = self.world.is_in_virtual_obstacle(x, y);
        if !origin_loaded && !in_virtual {
            return Some((x, y, z));
        }
        if origin_loaded && !in_virtual && self.world.stand_point_walkable(x, y, z, 128) == Some(true) {
            let fz = self.world.floor_z(x, y, z).unwrap_or(z);
            return Some((x, y, fz));
        }
        const DIRS: [(i32, i32); 8] = [
            (1, 0),
            (-1, 0),
            (0, 1),
            (0, -1),
            (1, 1),
            (1, -1),
            (-1, 1),
            (-1, -1),
        ];
        let mut first_walkable: Option<(i32, i32, i32)> = None;
        let origin_rx = l2_geodata_core::region_x_of(x);
        let origin_ry = l2_geodata_core::region_y_of(y);
        for radius in [32i32, 64, 96, 128] {
            for (dx, dy) in DIRS {
                let cx = x.saturating_add(dx.saturating_mul(radius));
                let cy = y.saturating_add(dy.saturating_mul(radius));
                if self.world.is_in_virtual_obstacle(cx, cy) {
                    continue;
                }
                let nrx = l2_geodata_core::region_x_of(cx);
                let nry = l2_geodata_core::region_y_of(cy);
                if self.format == GeodataFormat::L2g2 && (nrx, nry) != (origin_rx, origin_ry) {
                    let _ = self.ensure_hybrid_region(nrx, nry);
                }
                let neighbor_is_l2g2 =
                    self.format == GeodataFormat::L2g2 && self.l2g2.has_loaded_region(cx, cy);
                let neighbor_loaded = neighbor_is_l2g2 || self.world.has_loaded_region(cx, cy);
                if origin_loaded {
                    if !neighbor_loaded {
                        continue;
                    }
                } else if !neighbor_loaded {
                    return Some((cx, cy, z));
                }
                if neighbor_is_l2g2 {
                    if self
                        .l2g2
                        .stand_point_walkable(cx, cy, z, 128, &self.world)
                        == Some(true)
                    {
                        let fz = self.l2g2.floor_z(cx, cy, z).unwrap_or(z);
                        first_walkable.get_or_insert((cx, cy, fz));
                    }
                } else if self.world.stand_point_walkable(cx, cy, z, 128) == Some(true) {
                    let fz = self.world.floor_z(cx, cy, z).unwrap_or(z);
                    if self.world.is_flat_cell_16u(cx, cy, fz) == Some(true) {
                        return Some((cx, cy, fz));
                    }
                    first_walkable.get_or_insert((cx, cy, fz));
                }
            }
            if let Some(pos) = first_walkable {
                return Some(pos);
            }
        }
        // Only fall back to wide Z tolerance when no ground-level neighbor exists
        // (steep open terrain >128u off interpolated Z, never raised walls beside ground).
        if origin_loaded
            && !in_virtual
            && self.world.stand_point_walkable(x, y, z, u32::MAX) == Some(true)
        {
            let fz = self.world.floor_z(x, y, z).unwrap_or(z);
            return Some((x, y, fz));
        }
        if origin_loaded && !in_virtual {
            let rx = (x >> 15) + 20;
            let ry = (y >> 15) + 18;
            let mut seed = u32::from_ne_bytes(x.to_ne_bytes()).wrapping_mul(31)
                ^ u32::from_ne_bytes(y.to_ne_bytes()).wrapping_mul(17)
                ^ u32::from_ne_bytes(z.to_ne_bytes());
            if let Some((tx, ty, tz)) = self.world.get_test_pos(rx, ry, z, || {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                seed
            }) {
                let dx = i64::from(tx - x);
                let dy = i64::from(ty - y);
                if dx * dx + dy * dy <= 256 * 256
                    && !self.world.is_in_virtual_obstacle(tx, ty)
                    && self.world.stand_point_walkable(tx, ty, z, 128) == Some(true)
                    && let Some(fz) = self.world.floor_z(tx, ty, z)
                    && self.world.is_flat_cell_16u(tx, ty, fz) == Some(true)
                    && (fz - tz).abs() <= 16
                {
                    return Some((tx, ty, fz));
                }
            }
        }
        None
    }

    /// Checks line of sight between two world points, lazy-loading crossed
    /// regions on demand. Missing regions return `true` so servers without
    /// geodata files remain playable.
    pub(super) fn has_line_of_sight(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
    ) -> bool {
        let eye = self.l2g2.los_eye_offset();
        self.has_line_of_sight_with_eye_offsets(from, to, eye, eye)
    }

    /// Checks line of sight between two world points with explicit source and
    /// target eye-height offsets (raw UE2 units, ignored by legacy `.l2j`).
    pub(super) fn has_line_of_sight_with_eye_offsets(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        from_eye: f32,
        to_eye: f32,
    ) -> bool {
        let t0 = self.perf_start();
        let (garden_closed, siege_masks, clan_hall_closed_mask) = self.barrier_snapshot();
        let barriers = DynamicBarriers {
            garden_closed,
            siege_masks: &siege_masks,
            clan_hall_closed_mask,
        };
        let clear = match self.format {
            GeodataFormat::L2g2 => {
                let _ = self.ensure_hybrid_regions_along(from, to);
                let crossed = collect_crossed_regions(
                    f64::from(from.0),
                    f64::from(from.1),
                    f64::from(to.0),
                    f64::from(to.1),
                );
                let any_l2g2 = crossed
                    .iter()
                    .any(|&(rx, ry, _, _)| self.l2g2.get_region(rx, ry).is_some());
                let any_l2j = crossed
                    .iter()
                    .any(|&(rx, ry, _, _)| self.l2g2.get_region(rx, ry).is_none());
                if any_l2g2 && !any_l2j {
                    self.l2g2.has_line_of_sight_with_eye_offsets(
                        from,
                        to,
                        from_eye,
                        to_eye,
                        &self.world,
                        barriers,
                    )
                } else if !any_l2g2 {
                    self.l2j_has_line_of_sight_inner(from, to, barriers)
                } else {
                    self.hybrid_has_line_of_sight_inner(
                        from, to, from_eye, to_eye, &crossed, barriers,
                    )
                }
            }
            GeodataFormat::L2j | GeodataFormat::AbShadow => {
                let l2j_clear = self.l2j_has_line_of_sight_inner(from, to, barriers);
                if self.format == GeodataFormat::AbShadow
                    && self.ensure_l2g2_regions_along(from, to)
                {
                    let l2g2_clear = self.l2g2.has_line_of_sight_with_eye_offsets(
                        from,
                        to,
                        from_eye,
                        to_eye,
                        &self.world,
                        barriers,
                    );
                    self.shadow_stats.record_check();
                    if l2j_clear != l2g2_clear {
                        self.record_shadow_mismatch(
                            ShadowOp::LineOfSight,
                            from,
                            Some(to),
                            l2j_clear.to_string(),
                            l2g2_clear.to_string(),
                        );
                    }
                }
                l2j_clear
            }
        };
        self.record_perf_since(t0);
        clear
    }

    fn l2j_has_line_of_sight_inner(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        barriers: DynamicBarriers<'_>,
    ) -> bool {
        let start_rx = l2_geodata_core::region_x_of(from.0);
        let start_ry = l2_geodata_core::region_y_of(from.1);
        let end_rx = l2_geodata_core::region_x_of(to.0);
        let end_ry = l2_geodata_core::region_y_of(to.1);
        let mut l2j_clear = !self.world.fail_closed_missing_regions();
        if self.ensure_l2j_fallback_only(start_rx, start_ry)
            && self.ensure_l2j_fallback_only(end_rx, end_ry)
        {
            for _ in 0..16 {
                match self.world.has_line_of_sight(
                    f64::from(from.0),
                    f64::from(from.1),
                    f64::from(from.2),
                    f64::from(to.0),
                    f64::from(to.1),
                    f64::from(to.2),
                    barriers,
                ) {
                    l2_geodata_core::LosOutcome::Result(res) => {
                        l2j_clear = res;
                        break;
                    }
                    l2_geodata_core::LosOutcome::NeedRegion(rx, ry) => {
                        if !self.ensure_l2j_fallback_only(rx, ry) {
                            break;
                        }
                    }
                }
            }
        }
        l2j_clear
    }

    fn hybrid_has_line_of_sight_inner(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        from_eye: f32,
        to_eye: f32,
        crossed: &[(i32, i32, f64, f64)],
        barriers: DynamicBarriers<'_>,
    ) -> bool {
        let (fx, fy, fz) = (f64::from(from.0), f64::from(from.1), f64::from(from.2));
        let (tx, ty, tz) = (f64::from(to.0), f64::from(to.1), f64::from(to.2));
        if self
            .world
            .dynamic_barriers_block_segment(fx, fy, fz, tx, ty, tz, barriers, true)
            || self.world.virtual_obstacles_block_segment(fx, fy, tx, ty)
        {
            return false;
        }
        let dist_2d = (tx - fx).hypot(ty - fy);
        if dist_2d < 64.0 && !l2_geodata_core::los_near_2d_clear(dist_2d, from.2, to.2) {
            return false;
        }
        let seg_len = dist_2d.max(1.0);
        let default_eye = self.l2g2.los_eye_offset();
        let fe = if from_eye.is_finite() && from_eye >= 0.0 {
            f64::from(from_eye)
        } else {
            f64::from(default_eye)
        };
        let te = if to_eye.is_finite() && to_eye >= 0.0 {
            f64::from(to_eye)
        } else {
            f64::from(default_eye)
        };
        let eye_at = |t: f64| -> f64 { fe + (te - fe) * t };
        let point_at_eye = |t: f64| -> [f32; 3] {
            [
                (fx + (tx - fx) * t) as f32,
                (fy + (ty - fy) * t) as f32,
                (fz + (tz - fz) * t + eye_at(t)) as f32,
            ]
        };
        let pad_t = (1.5 / seg_len).min(0.25);
        let fail_closed = self.world.fail_closed_missing_regions();
        for (idx, &(rx, ry, t0, t1)) in crossed.iter().enumerate() {
            let eps_t = (1.0 / seg_len).min((t1 - t0) * 0.25);
            let a_t = if idx > 0 { t0 + eps_t } else { t0 };
            let b_t = if idx + 1 < crossed.len() {
                t1 - eps_t
            } else {
                t1
            };
            let p0 = (
                fx + (tx - fx) * a_t,
                fy + (ty - fy) * a_t,
                fz + (tz - fz) * a_t,
            );
            let p1 = (
                fx + (tx - fx) * b_t,
                fy + (ty - fy) * b_t,
                fz + (tz - fz) * b_t,
            );
            if let Some(region) = self.l2g2.get_region(rx, ry) {
                if b_t > a_t
                    && region
                        .raycast_server(point_at_eye(a_t), point_at_eye(b_t))
                        .is_some()
                {
                    return false;
                }
                if crossed.len() > 1 {
                    if idx + 1 < crossed.len() {
                        let s0 = (t1 - pad_t).max(0.0);
                        let s1 = (t1 + pad_t).min(1.0);
                        if region
                            .raycast_server(point_at_eye(s0), point_at_eye(s1))
                            .is_some()
                        {
                            return false;
                        }
                    }
                    if idx > 0 {
                        let s0 = (t0 - pad_t).max(0.0);
                        let s1 = (t0 + pad_t).min(1.0);
                        if region
                            .raycast_server(point_at_eye(s0), point_at_eye(s1))
                            .is_some()
                        {
                            return false;
                        }
                    }
                }
            } else if self.ensure_l2j_fallback_only(rx, ry) {
                let mut slice_clear = !fail_closed;
                for _ in 0..8 {
                    match self
                        .world
                        .has_line_of_sight(p0.0, p0.1, p0.2, p1.0, p1.1, p1.2, barriers)
                    {
                        l2_geodata_core::LosOutcome::Result(res) => {
                            slice_clear = res;
                            break;
                        }
                        l2_geodata_core::LosOutcome::NeedRegion(nrx, nry) => {
                            if !self.ensure_l2j_fallback_only(nrx, nry) {
                                break;
                            }
                        }
                    }
                }
                if !slice_clear {
                    return false;
                }
            } else if fail_closed {
                return false;
            }
        }
        true
    }

    /// Checks straight-line geodata walkability between two world points,
    /// lazy-loading crossed regions on demand. Missing regions return `true`
    /// unless `fail_closed_missing_regions` is enabled.
    pub(super) fn can_walk_straight(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
    ) -> bool {
        self.walk_straight_end(from, to).0
    }

    /// Traces a straight-line geodata walk from `from` to `to`, returning
    /// `(reached, clamped_world_pos)` with `clamped_world_pos` at the last
    /// safe point when blocked. Missing regions return `(true, to)` unless
    /// `fail_closed_missing_regions` is enabled.
    pub(super) fn walk_straight_end(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
    ) -> (bool, (i32, i32, i32)) {
        let t0 = self.perf_start();
        let (garden_closed, siege_masks, clan_hall_closed_mask) = self.barrier_snapshot();
        let barriers = DynamicBarriers {
            garden_closed,
            siege_masks: &siege_masks,
            clan_hall_closed_mask,
        };
        let (can_walk, end_pos) = match self.format {
            GeodataFormat::L2g2 => {
                let _ = self.ensure_hybrid_regions_along(from, to);
                let crossed = collect_crossed_regions(
                    f64::from(from.0),
                    f64::from(from.1),
                    f64::from(to.0),
                    f64::from(to.1),
                );
                let any_l2g2 = crossed
                    .iter()
                    .any(|&(rx, ry, _, _)| self.l2g2.get_region(rx, ry).is_some());
                let any_l2j = crossed
                    .iter()
                    .any(|&(rx, ry, _, _)| self.l2g2.get_region(rx, ry).is_none());
                if any_l2g2 && !any_l2j {
                    self.l2g2
                        .walk_straight_end(from, to, &self.world, barriers)
                } else if !any_l2g2 {
                    self.l2j_walk_straight_end_inner(from, to, barriers)
                } else {
                    self.hybrid_walk_straight_end_inner(from, to, &crossed, barriers)
                }
            }
            GeodataFormat::L2j | GeodataFormat::AbShadow => {
                let (l2j_ok, l2j_end) = self.l2j_walk_straight_end_inner(from, to, barriers);
                if self.format == GeodataFormat::AbShadow
                    && self.ensure_l2g2_regions_along(from, to)
                {
                    let (l2g2_ok, l2g2_end) =
                        self.l2g2
                            .walk_straight_end(from, to, &self.world, barriers);
                    self.shadow_stats.record_check();
                    if l2j_ok != l2g2_ok {
                        self.record_shadow_mismatch(
                            ShadowOp::WalkStraight,
                            from,
                            Some(to),
                            format!("{l2j_ok}@{l2j_end:?}"),
                            format!("{l2g2_ok}@{l2g2_end:?}"),
                        );
                    }
                }
                (l2j_ok, l2j_end)
            }
        };
        self.record_perf_since(t0);
        (can_walk, end_pos)
    }

    /// Traces a straight-line walk with optional `RDO1` drop-links (`allow_drops = true`
    /// is reserved strictly for player handlers; bots/NPCs/combat/fear-flee MUST keep
    /// using [`Self::walk_straight_end`] which stays at `allow_drops = false`).
    pub(super) fn walk_straight_end_with_drops(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        allow_drops: bool,
        is_player: bool,
    ) -> GeoWalkResult {
        if !allow_drops {
            let (reached, end) = self.walk_straight_end(from, to);
            return GeoWalkResult {
                reached,
                end_pos: [f64::from(end.0), f64::from(end.1), f64::from(end.2)],
                drop_used: None,
            };
        }
        let t0 = self.perf_start();
        let (garden_closed, siege_masks, clan_hall_closed_mask) = self.barrier_snapshot();
        let barriers = DynamicBarriers {
            garden_closed,
            siege_masks: &siege_masks,
            clan_hall_closed_mask,
        };
        let res = match self.format {
            GeodataFormat::L2g2 => {
                let _ = self.ensure_hybrid_regions_along(from, to);
                let crossed = collect_crossed_regions(
                    f64::from(from.0),
                    f64::from(from.1),
                    f64::from(to.0),
                    f64::from(to.1),
                );
                let any_l2g2 = crossed
                    .iter()
                    .any(|&(rx, ry, _, _)| self.l2g2.get_region(rx, ry).is_some());
                let any_l2j = crossed
                    .iter()
                    .any(|&(rx, ry, _, _)| self.l2g2.get_region(rx, ry).is_none());
                if any_l2g2 && !any_l2j {
                    self.l2g2.walk_straight_end_with_drops(
                        from,
                        to,
                        true,
                        is_player,
                        &self.world,
                        barriers,
                    )
                } else if !any_l2g2 {
                    let (reached, end) = self.l2j_walk_straight_end_inner(from, to, barriers);
                    GeoWalkResult {
                        reached,
                        end_pos: [f64::from(end.0), f64::from(end.1), f64::from(end.2)],
                        drop_used: None,
                    }
                } else {
                    let (reached, end) =
                        self.hybrid_walk_straight_end_inner(from, to, &crossed, barriers);
                    GeoWalkResult {
                        reached,
                        end_pos: [f64::from(end.0), f64::from(end.1), f64::from(end.2)],
                        drop_used: None,
                    }
                }
            }
            GeodataFormat::L2j | GeodataFormat::AbShadow => {
                let (reached, end) = self.walk_straight_end(from, to);
                GeoWalkResult {
                    reached,
                    end_pos: [f64::from(end.0), f64::from(end.1), f64::from(end.2)],
                    drop_used: None,
                }
            }
        };
        self.record_perf_since(t0);
        res
    }

    fn l2j_walk_straight_end_inner(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        barriers: DynamicBarriers<'_>,
    ) -> (bool, (i32, i32, i32)) {
        let start_rx = l2_geodata_core::region_x_of(from.0);
        let start_ry = l2_geodata_core::region_y_of(from.1);
        let end_rx = l2_geodata_core::region_x_of(to.0);
        let end_ry = l2_geodata_core::region_y_of(to.1);
        let mut l2j_ok = !self.world.fail_closed_missing_regions();
        let mut l2j_end = if l2j_ok { to } else { from };
        if self.ensure_region_inner(start_rx, start_ry, false)
            && self.ensure_region_inner(end_rx, end_ry, false)
        {
            for _ in 0..16 {
                match self.world.walk_straight(
                    f64::from(from.0),
                    f64::from(from.1),
                    f64::from(from.2),
                    f64::from(to.0),
                    f64::from(to.1),
                    f64::from(to.2),
                    barriers,
                ) {
                    l2_geodata_core::WalkStraightOutcome::Result {
                        reached,
                        stop_cx,
                        stop_cy,
                        stop_cz,
                    } => {
                        l2j_ok = reached;
                        if !reached {
                            l2j_end = (
                                stop_cx.saturating_mul(16).saturating_add(8),
                                stop_cy.saturating_mul(16).saturating_add(8),
                                super::f64_to_i32(stop_cz),
                            );
                        }
                        break;
                    }
                    l2_geodata_core::WalkStraightOutcome::NeedRegion(rx, ry) => {
                        if !self.ensure_region_inner(rx, ry, false) {
                            break;
                        }
                    }
                }
            }
        }
        (l2j_ok, l2j_end)
    }

    fn hybrid_walk_straight_end_inner(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        crossed: &[(i32, i32, f64, f64)],
        barriers: DynamicBarriers<'_>,
    ) -> (bool, (i32, i32, i32)) {
        const SEAM_MAX_STEP_Z: f32 = 64.0;
        let (fx, fy, fz) = (f64::from(from.0), f64::from(from.1), f64::from(from.2));
        let (tx, ty, tz) = (f64::from(to.0), f64::from(to.1), f64::from(to.2));
        if self
            .world
            .dynamic_barriers_block_segment(fx, fy, fz, tx, ty, tz, barriers, false)
            || self.world.virtual_obstacles_block_segment(fx, fy, tx, ty)
        {
            return (false, from);
        }
        let seg_len = (tx - fx).hypot(ty - fy).max(1.0);
        let min_clearance = self.l2g2.min_walk_clearance();
        let fail_closed = self.world.fail_closed_missing_regions();
        let mut last_ok = from;
        let mut cur_z = fz;
        for (idx, &(rx, ry, t0, t1)) in crossed.iter().enumerate() {
            let eps_t = (1.0 / seg_len).min((t1 - t0) * 0.25);
            let a_t = if idx > 0 { t0 + eps_t } else { t0 };
            let b_t = if idx + 1 < crossed.len() {
                t1 - eps_t
            } else {
                t1
            };
            let x0 = fx + (tx - fx) * a_t;
            let y0 = fy + (ty - fy) * a_t;
            let x1 = fx + (tx - fx) * b_t;
            let y1 = fy + (ty - fy) * b_t;
            let z1_hint = fz + (tz - fz) * b_t;
            if let Some(region) = self.l2g2.get_region(rx, ry).cloned() {
                let z0 = if idx > 0 {
                    match region.floor_z_server(x0 as f32, y0 as f32, cur_z as f32, SEAM_MAX_STEP_Z)
                    {
                        Some((gz0, tag0))
                            if tag0.is_walkable()
                                && (gz0 - cur_z as f32).abs() <= SEAM_MAX_STEP_Z =>
                        {
                            gz0
                        }
                        _ => return (false, last_ok),
                    }
                } else {
                    cur_z as f32
                };
                let z1 = match region.floor_z_server(
                    x1 as f32,
                    y1 as f32,
                    z1_hint as f32,
                    SEAM_MAX_STEP_Z,
                ) {
                    Some((gz1, tag1)) if tag1.is_walkable() => gz1,
                    _ => return (false, last_ok),
                };
                let (reached, stop) =
                    region.walk_straight_end_server([x0 as f32, y0 as f32, z0], [x1 as f32, y1 as f32, z1], min_clearance);
                let stop_i = (stop[0].round() as i32, stop[1].round() as i32, stop[2].round() as i32);
                if !reached {
                    return (false, stop_i);
                }
                let probe_h = (min_clearance * 0.5).clamp(4.0, 24.0);
                let pad_t = (1.5 / seg_len).min(0.25);
                if idx + 1 < crossed.len() {
                    let s0 = (t1 - pad_t).max(0.0);
                    let s1 = (t1 + pad_t).min(1.0);
                    let a = [
                        (fx + (tx - fx) * s0) as f32,
                        (fy + (ty - fy) * s0) as f32,
                        z1 + probe_h,
                    ];
                    let b = [
                        (fx + (tx - fx) * s1) as f32,
                        (fy + (ty - fy) * s1) as f32,
                        z1 + probe_h,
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
                        z0 + probe_h,
                    ];
                    let b = [
                        (fx + (tx - fx) * s1) as f32,
                        (fy + (ty - fy) * s1) as f32,
                        z0 + probe_h,
                    ];
                    if region.raycast_server(a, b).is_some() {
                        return (false, last_ok);
                    }
                }
                cur_z = f64::from(z1);
                last_ok = (x1.floor() as i32, y1.floor() as i32, z1.round() as i32);
            } else if self.ensure_region_inner(rx, ry, false) {
                let x0_i = x0.floor() as i32;
                let y0_i = y0.floor() as i32;
                let z0_i = if idx > 0 {
                    let Some(gz0) = self.world.floor_z(x0_i, y0_i, cur_z.round() as i32) else {
                        return (false, last_ok);
                    };
                    if (gz0 as f32 - cur_z as f32).abs() > SEAM_MAX_STEP_Z
                        || self.world.stand_point_walkable(x0_i, y0_i, gz0, u32::MAX)
                            == Some(false)
                    {
                        return (false, last_ok);
                    }
                    gz0
                } else {
                    cur_z.round() as i32
                };
                let x1_i = x1.floor() as i32;
                let y1_i = y1.floor() as i32;
                let Some(z1_i) = self.world.floor_z(x1_i, y1_i, z1_hint.round() as i32) else {
                    return (false, last_ok);
                };
                let mut ok = !fail_closed;
                let mut stop_pos = last_ok;
                for _ in 0..8 {
                    match self.world.walk_straight(
                        x0,
                        y0,
                        f64::from(z0_i),
                        x1,
                        y1,
                        f64::from(z1_i),
                        barriers,
                    ) {
                        l2_geodata_core::WalkStraightOutcome::Result {
                            reached,
                            stop_cx,
                            stop_cy,
                            stop_cz,
                        } => {
                            ok = reached;
                            stop_pos = if reached {
                                (x1_i, y1_i, z1_i)
                            } else {
                                (
                                    stop_cx.saturating_mul(16).saturating_add(8),
                                    stop_cy.saturating_mul(16).saturating_add(8),
                                    super::f64_to_i32(stop_cz),
                                )
                            };
                            break;
                        }
                        l2_geodata_core::WalkStraightOutcome::NeedRegion(nrx, nry) => {
                            if !self.ensure_region_inner(nrx, nry, false) {
                                break;
                            }
                        }
                    }
                }
                if !ok {
                    return (false, stop_pos);
                }
                cur_z = f64::from(z1_i);
                last_ok = (x1_i, y1_i, z1_i);
            } else if fail_closed {
                return (false, last_ok);
            } else {
                cur_z = z1_hint;
                last_ok = (
                    x1.round() as i32,
                    y1.round() as i32,
                    z1_hint.round() as i32,
                );
            }
        }
        (true, to)
    }

    #[cfg(test)]
    pub(super) fn register_test_region(
        &mut self,
        rx: i32,
        ry: i32,
        index: Vec<i32>,
        bytes: Vec<u8>,
    ) -> Result<(), &'static str> {
        let region = Arc::new(RegionData::new(index, bytes)?);
        self.world.register_shared_region(rx, ry, region)?;
        self.missing.remove(&(rx, ry));
        self.loaded.insert((rx, ry));
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn test_region_with_wall_block(
        floor_z: i16,
        wall_z: i16,
        wall_x: i32,
        wall_y: i32,
    ) -> (Vec<i32>, Vec<u8>) {
        let mut index = vec![0i32; BLOCKS];
        let fz = floor_z.to_le_bytes();
        let wz = wall_z.to_le_bytes();
        let bytes = vec![0u8, fz[0], fz[1], 0u8, wz[0], wz[1]];
        let block_x = (wall_x.rem_euclid(32768) >> 7) as usize;
        let block_y = (wall_y.rem_euclid(32768) >> 7) as usize;
        index[(block_x << 8) + block_y] = 3;
        (index, bytes)
    }

    /// Finds a walkable path, loading needed regions on demand.
    #[cfg_attr(not(feature = "bots"), allow(dead_code))]
    pub(super) fn find_path(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
    ) -> Option<Vec<(i32, i32, i32)>> {
        self.find_path_with_goal(from, to, 48.0, 128.0)
    }

    /// Finds a walkable path with explicit goal radius and Z tolerance.
    pub(super) fn find_path_with_goal(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        goal_radius: f64,
        goal_z_tolerance: f64,
    ) -> Option<Vec<(i32, i32, i32)>> {
        self.find_path_with_options(from, to, 24_000, goal_radius, goal_z_tolerance)
    }

    /// Finds a walkable path with an explicit A* node budget, goal radius, and Z tolerance.
    pub(super) fn find_path_with_options(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        max_nodes: u32,
        goal_radius: f64,
        goal_z_tolerance: f64,
    ) -> Option<Vec<(i32, i32, i32)>> {
        let t0 = self.perf_start();
        let (garden_closed, siege_masks, clan_hall_closed_mask) = self.barrier_snapshot();
        let barriers = DynamicBarriers {
            garden_closed,
            siege_masks: &siege_masks,
            clan_hall_closed_mask,
        };
        let result = if self.format == GeodataFormat::L2g2 {
            let _ = self.ensure_hybrid_regions_along(from, to);
            let crossed = collect_crossed_regions(
                f64::from(from.0),
                f64::from(from.1),
                f64::from(to.0),
                f64::from(to.1),
            );
            let any_l2g2 = crossed
                .iter()
                .any(|&(rx, ry, _, _)| self.l2g2.get_region(rx, ry).is_some());
            let any_l2j = crossed
                .iter()
                .any(|&(rx, ry, _, _)| self.l2g2.get_region(rx, ry).is_none());
            if any_l2g2 && !any_l2j {
                self.l2g2.find_path_with_goal(
                    from,
                    to,
                    max_nodes,
                    goal_radius,
                    goal_z_tolerance,
                    &self.world,
                    barriers,
                )
            } else if !any_l2g2 {
                self.l2j_find_path_inner(
                    from,
                    to,
                    max_nodes,
                    goal_radius,
                    goal_z_tolerance,
                    barriers,
                )
            } else {
                self.hybrid_find_path_inner(
                    from,
                    to,
                    max_nodes,
                    goal_radius,
                    goal_z_tolerance,
                    barriers,
                )
            }
        } else {
            self.l2j_find_path_inner(
                from,
                to,
                max_nodes,
                goal_radius,
                goal_z_tolerance,
                barriers,
            )
        };
        self.record_perf_since(t0);
        result
    }

    fn l2j_find_path_inner(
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
        let start_rx = (from.0 >> 15) + 20;
        let start_ry = (from.1 >> 15) + 18;
        let end_rx = (to.0 >> 15) + 20;
        let end_ry = (to.1 >> 15) + 18;
        let mut found = None;
        if self.ensure_l2j_fallback_only(start_rx, start_ry)
            && self.ensure_l2j_fallback_only(end_rx, end_ry)
        {
            for _ in 0..64 {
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
                    FindPathOutcome::Found { points, .. } => {
                        let out: Vec<(i32, i32, i32)> = points
                            .into_iter()
                            .map(|(x, y, z)| (x.round() as i32, y.round() as i32, z.round() as i32))
                            .collect();
                        found = Some(out);
                        break;
                    }
                    FindPathOutcome::NeedRegion(rx, ry) => {
                        if self.format == GeodataFormat::L2g2
                            && self.ensure_l2g2_region_inner(rx, ry, false)
                        {
                            // Keep `.l2g2`-owned neighbors absent from `self.world` so `.l2j`
                            // fallback files are never loaded; outer stitch validates crossings.
                            let _ = self.world.register_missing_region(rx, ry);
                            continue;
                        }
                        if !self.ensure_region_inner(rx, ry, false) {
                            break;
                        }
                    }
                    FindPathOutcome::NotFound { .. } => break,
                }
            }
        }
        found
    }

    #[allow(clippy::too_many_arguments)]
    fn hybrid_find_path_inner(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        max_nodes: u32,
        goal_radius: f64,
        goal_z_tolerance: f64,
        barriers: DynamicBarriers<'_>,
    ) -> Option<Vec<(i32, i32, i32)>> {
        use std::cmp::Reverse;
        use std::collections::BinaryHeap;

        const MAX_HOPS: usize = 8;
        const MAX_EXPANDED: usize = 32;
        const MAX_CHAINS: usize = 4;
        const MAX_PORTALS: usize = 8;
        const SEAM_INSET: f32 = 16.0;
        const SEAM_MAX_STEP_Z: f32 = 64.0;

        let srx = l2_geodata_core::region_x_of(from.0);
        let sry = l2_geodata_core::region_y_of(from.1);
        let erx = l2_geodata_core::region_x_of(to.0);
        let ery = l2_geodata_core::region_y_of(to.1);
        if self.ensure_hybrid_region(srx, sry).is_none()
            || self.ensure_hybrid_region(erx, ery).is_none()
        {
            return None;
        }
        let crossed = collect_crossed_regions(
            f64::from(from.0),
            f64::from(from.1),
            f64::from(to.0),
            f64::from(to.1),
        );
        if crossed
            .iter()
            .all(|&(rx, ry, _, _)| self.ensure_hybrid_region(rx, ry).is_some())
            && self
                .hybrid_walk_straight_end_inner(from, to, &crossed, barriers)
                .0
        {
            return Some(vec![from, to]);
        }

        // Cardinal best-first search over loaded regions (either `.l2g2` or `.l2j`).
        let manhattan = |a: (i32, i32), b: (i32, i32)| -> usize {
            a.0.abs_diff(b.0) as usize + a.1.abs_diff(b.1) as usize
        };
        let mut heap: BinaryHeap<Reverse<(usize, usize, Vec<(i32, i32)>)>> = BinaryHeap::new();
        let mut visits: HashMap<(i32, i32), usize> = HashMap::new();
        let mut chains: Vec<Vec<(i32, i32)>> = Vec::new();
        let mut expanded = 0usize;
        heap.push(Reverse((manhattan((srx, sry), (erx, ery)), 1, vec![(srx, sry)])));
        while let Some(Reverse((_f, _g, chain))) = heap.pop() {
            if expanded >= MAX_EXPANDED || chains.len() >= MAX_CHAINS {
                break;
            }
            let cur = *chain.last().expect("non-empty chain");
            if cur == (erx, ery) {
                chains.push(chain);
                continue;
            }
            let seen = visits.entry(cur).or_insert(0);
            if *seen >= MAX_CHAINS {
                continue;
            }
            *seen += 1;
            expanded += 1;
            if chain.len() >= MAX_HOPS {
                continue;
            }
            for (dx, dy) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                let nbr = (cur.0 + dx, cur.1 + dy);
                if chain.contains(&nbr) || self.ensure_hybrid_region(nbr.0, nbr.1).is_none() {
                    continue;
                }
                let mut next = chain.clone();
                next.push(nbr);
                let g = next.len();
                let h = manhattan(nbr, (erx, ery));
                if g + h <= MAX_HOPS {
                    heap.push(Reverse((g + h, g, next)));
                }
            }
        }

        let mut calls_left = 32usize;
        for chain in chains {
            let per_region_budget = (max_nodes / chain.len().max(1) as u32).max(1);
            let mut stitched: Vec<(i32, i32, i32)> = Vec::new();
            let mut ok = true;
            let mut cur_pt = from;
            for idx in 0..chain.len() {
                if calls_left == 0 {
                    ok = false;
                    break;
                }
                let k0 = chain[idx];
                if idx + 1 == chain.len() {
                    calls_left -= 1;
                    let seg = if self.l2g2.get_region(k0.0, k0.1).is_some() {
                        self.l2g2.find_path_with_goal(
                            cur_pt,
                            to,
                            per_region_budget,
                            goal_radius,
                            goal_z_tolerance,
                            &self.world,
                            barriers,
                        )
                    } else {
                        self.l2j_find_path_inner(
                            cur_pt,
                            to,
                            per_region_budget,
                            goal_radius,
                            goal_z_tolerance,
                            barriers,
                        )
                    };
                    if let Some(pts) = seg {
                        let valid_crossings = if self.l2g2.get_region(k0.0, k0.1).is_some() {
                            true
                        } else {
                            pts.windows(2).all(|w| {
                                let (a, b) = (w[0], w[1]);
                                let rx_a = l2_geodata_core::region_x_of(a.0);
                                let ry_a = l2_geodata_core::region_y_of(a.1);
                                let rx_b = l2_geodata_core::region_x_of(b.0);
                                let ry_b = l2_geodata_core::region_y_of(b.1);
                                if (rx_a, ry_a) == k0 && (rx_b, ry_b) == k0 {
                                    true
                                } else {
                                    let sub = collect_crossed_regions(
                                        f64::from(a.0),
                                        f64::from(a.1),
                                        f64::from(b.0),
                                        f64::from(b.1),
                                    );
                                    self.hybrid_walk_straight_end_inner(a, b, &sub, barriers).0
                                }
                            })
                        };
                        if valid_crossings {
                            stitched.extend(pts);
                        } else {
                            ok = false;
                        }
                    } else {
                        ok = false;
                    }
                    break;
                }
                let k1 = chain[idx + 1];
                let axis: u8 = if k1.0 != k0.0 { 0 } else { 1 };
                let max_edge_0 = if axis == 0 { k1.0 > k0.0 } else { k1.1 > k0.1 };
                const REGION_WORLD_SIZE_I32: i32 = 32_768;
                let region_sz = REGION_WORLD_SIZE_I32 as f32;
                let ox0 = ((k0.0 - l2_geodata_core::REGION_OFFSET_X) * REGION_WORLD_SIZE_I32) as f32;
                let oy0 = ((k0.1 - l2_geodata_core::REGION_OFFSET_Y) * REGION_WORLD_SIZE_I32) as f32;
                let ox1 = ((k1.0 - l2_geodata_core::REGION_OFFSET_X) * REGION_WORLD_SIZE_I32) as f32;
                let oy1 = ((k1.1 - l2_geodata_core::REGION_OFFSET_Y) * REGION_WORLD_SIZE_I32) as f32;
                let border_w = if axis == 0 {
                    if max_edge_0 { ox0 + region_sz } else { ox0 }
                } else if max_edge_0 {
                    oy0 + region_sz
                } else {
                    oy0
                };
                let (min_along, max_along) = if axis == 0 {
                    (oy0 + SEAM_INSET, oy0 + region_sz - SEAM_INSET)
                } else {
                    (ox0 + SEAM_INSET, ox0 + region_sz - SEAM_INSET)
                };
                let (a_perp, b_perp, a_along, b_along) = if axis == 0 {
                    (cur_pt.0 as f32, to.0 as f32, cur_pt.1 as f32, to.1 as f32)
                } else {
                    (cur_pt.1 as f32, to.1 as f32, cur_pt.0 as f32, to.0 as f32)
                };
                let pref_along = if (b_perp - a_perp).abs() > 1e-4 {
                    let t = ((border_w - a_perp) / (b_perp - a_perp)).clamp(0.0, 1.0);
                    (a_along + (b_along - a_along) * t).clamp(min_along, max_along)
                } else {
                    ((a_along + b_along) * 0.5).clamp(min_along, max_along)
                };
                let hint_z = ((cur_pt.2 + to.2) as f32) * 0.5;
                let mut samples: Vec<(f32, f32)> = vec![(pref_along, hint_z)];
                if let Some(r0) = self.l2g2.get_region(k0.0, k0.1) {
                    for (a, z) in L2g2Backend::border_samples_server(
                        r0,
                        axis,
                        max_edge_0,
                        pref_along,
                        MAX_PORTALS * 2,
                    ) {
                        samples.push((a.clamp(min_along, max_along), z));
                    }
                }
                if let Some(r1) = self.l2g2.get_region(k1.0, k1.1) {
                    for (a, z) in L2g2Backend::border_samples_server(
                        r1,
                        axis,
                        !max_edge_0,
                        pref_along,
                        MAX_PORTALS * 2,
                    ) {
                        samples.push((a.clamp(min_along, max_along), z));
                    }
                }
                for offset in [-1024.0f32, -512.0, -256.0, -128.0, -64.0, 64.0, 128.0, 256.0, 512.0, 1024.0] {
                    samples.push(((pref_along + offset).clamp(min_along, max_along), hint_z));
                }

                let mut portals: Vec<(f32, (i32, i32, i32), (i32, i32, i32))> = Vec::new();
                for (along, z_guess) in samples {
                    if portals.iter().any(|(pa, _, _)| (along - *pa).abs() < 48.0) {
                        continue;
                    }
                    let (p0x, p0y, p1x, p1y) = if axis == 0 {
                        let x0 = if max_edge_0 { ox0 + region_sz - SEAM_INSET } else { ox0 + SEAM_INSET };
                        let x1 = if max_edge_0 { ox1 + SEAM_INSET } else { ox1 + region_sz - SEAM_INSET };
                        (x0, along, x1, along)
                    } else {
                        let y0 = if max_edge_0 { oy0 + region_sz - SEAM_INSET } else { oy0 + SEAM_INSET };
                        let y1 = if max_edge_0 { oy1 + SEAM_INSET } else { oy1 + region_sz - SEAM_INSET };
                        (along, y0, along, y1)
                    };
                    let z0 = if let Some(r0) = self.l2g2.get_region(k0.0, k0.1) {
                        match r0.floor_z_server(p0x, p0y, z_guess, SEAM_MAX_STEP_Z) {
                            Some((z, t)) if t.is_walkable() => z,
                            _ => continue,
                        }
                    } else {
                        match self.world.floor_z(p0x.floor() as i32, p0y.floor() as i32, z_guess.round() as i32) {
                            Some(z) if self.world.stand_point_walkable(p0x.floor() as i32, p0y.floor() as i32, z, u32::MAX) == Some(true) => z as f32,
                            _ => continue,
                        }
                    };
                    let z1 = if let Some(r1) = self.l2g2.get_region(k1.0, k1.1) {
                        match r1.floor_z_server(p1x, p1y, z0, SEAM_MAX_STEP_Z) {
                            Some((z, t)) if t.is_walkable() => z,
                            _ => continue,
                        }
                    } else {
                        match self.world.floor_z(p1x.floor() as i32, p1y.floor() as i32, z0.round() as i32) {
                            Some(z) if self.world.stand_point_walkable(p1x.floor() as i32, p1y.floor() as i32, z, u32::MAX) == Some(true) => z as f32,
                            _ => continue,
                        }
                    };
                    if (z1 - z0).abs() > SEAM_MAX_STEP_Z {
                        continue;
                    }
                    let p0 = (p0x.round() as i32, p0y.round() as i32, z0.round() as i32);
                    let p1 = (p1x.round() as i32, p1y.round() as i32, z1.round() as i32);
                    let sub_cross = collect_crossed_regions(
                        f64::from(p0.0),
                        f64::from(p0.1),
                        f64::from(p1.0),
                        f64::from(p1.1),
                    );
                    if !self
                        .hybrid_walk_straight_end_inner(p0, p1, &sub_cross, barriers)
                        .0
                    {
                        continue;
                    }
                    portals.push((along, p0, p1));
                }
                portals.sort_unstable_by(|a, b| {
                    (a.0 - pref_along)
                        .abs()
                        .total_cmp(&(b.0 - pref_along).abs())
                });
                portals.truncate(MAX_PORTALS);

                let mut advanced = false;
                for (_along, p_a, p_b) in portals {
                    if calls_left == 0 {
                        break;
                    }
                    calls_left -= 1;
                    let seg = if self.l2g2.get_region(k0.0, k0.1).is_some() {
                        self.l2g2.find_path_with_goal(
                            cur_pt,
                            p_a,
                            per_region_budget,
                            48.0,
                            128.0,
                            &self.world,
                            barriers,
                        )
                    } else {
                        self.l2j_find_path_inner(cur_pt, p_a, per_region_budget, 48.0, 128.0, barriers)
                    };
                    if let Some(pts) = seg {
                        let valid_crossings = if self.l2g2.get_region(k0.0, k0.1).is_some() {
                            true
                        } else {
                            pts.windows(2).all(|w| {
                                let (a, b) = (w[0], w[1]);
                                let rx_a = l2_geodata_core::region_x_of(a.0);
                                let ry_a = l2_geodata_core::region_y_of(a.1);
                                let rx_b = l2_geodata_core::region_x_of(b.0);
                                let ry_b = l2_geodata_core::region_y_of(b.1);
                                if (rx_a, ry_a) == k0 && (rx_b, ry_b) == k0 {
                                    true
                                } else {
                                    let sub = collect_crossed_regions(
                                        f64::from(a.0),
                                        f64::from(a.1),
                                        f64::from(b.0),
                                        f64::from(b.1),
                                    );
                                    self.hybrid_walk_straight_end_inner(a, b, &sub, barriers).0
                                }
                            })
                        };
                        let last_pt = pts.last().copied().unwrap_or(cur_pt);
                        let sub_final = collect_crossed_regions(
                            f64::from(last_pt.0),
                            f64::from(last_pt.1),
                            f64::from(p_b.0),
                            f64::from(p_b.1),
                        );
                        let final_crossing_ok = last_pt == p_b
                            || self
                                .hybrid_walk_straight_end_inner(last_pt, p_b, &sub_final, barriers)
                                .0;
                        if valid_crossings && final_crossing_ok {
                            stitched.extend(pts);
                            cur_pt = p_b;
                            advanced = true;
                            break;
                        }
                    }
                }
                if !advanced {
                    ok = false;
                    break;
                }
            }
            if ok && !stitched.is_empty() {
                stitched.dedup();
                return Some(stitched);
            }
        }
        None
    }

    /// Configures whether missing/empty regions fail closed (blocking LOS and straight walk).
    #[allow(dead_code)]
    pub(super) fn set_fail_closed_missing_regions(&mut self, fail_closed: bool) {
        self.world.set_fail_closed_missing_regions(fail_closed);
        self.l2g2.set_fail_closed_missing_regions(fail_closed);
    }

    /// Returns whether missing/empty regions currently fail closed.
    #[allow(dead_code)]
    pub(super) fn fail_closed_missing_regions(&self) -> bool {
        self.world.fail_closed_missing_regions()
    }

    /// Floating / swimming straight-line walk check (`MoveStraightFloating`).
    pub(super) fn walk_straight_floating_end(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        surface_height: Option<f64>,
    ) -> (bool, (i32, i32, i32)) {
        let t0 = self.perf_start();
        let (garden_closed, siege_masks, clan_hall_closed_mask) = self.barrier_snapshot();
        let barriers = DynamicBarriers {
            garden_closed,
            siege_masks: &siege_masks,
            clan_hall_closed_mask,
        };
        if self.format == GeodataFormat::L2g2 {
            let _ = self.ensure_hybrid_regions_along(from, to);
            let crossed = collect_crossed_regions(
                f64::from(from.0),
                f64::from(from.1),
                f64::from(to.0),
                f64::from(to.1),
            );
            let any_l2g2 = crossed
                .iter()
                .any(|&(rx, ry, _, _)| self.l2g2.get_region(rx, ry).is_some());
            let any_l2j = crossed
                .iter()
                .any(|&(rx, ry, _, _)| self.l2g2.get_region(rx, ry).is_none());
            let res = if any_l2g2 && !any_l2j {
                self.l2g2.walk_straight_floating_end(
                    from,
                    to,
                    surface_height,
                    &self.world,
                    barriers,
                )
            } else if !any_l2g2 {
                self.l2j_walk_straight_floating_end_inner(from, to, surface_height, barriers)
            } else {
                self.hybrid_walk_straight_floating_end_inner(
                    from,
                    to,
                    surface_height,
                    &crossed,
                    barriers,
                )
            };
            self.record_perf_since(t0);
            return res;
        }
        let res = self.l2j_walk_straight_floating_end_inner(from, to, surface_height, barriers);
        self.record_perf_since(t0);
        res
    }

    fn l2j_walk_straight_floating_end_inner(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        surface_height: Option<f64>,
        barriers: DynamicBarriers<'_>,
    ) -> (bool, (i32, i32, i32)) {
        let start_rx = l2_geodata_core::region_x_of(from.0);
        let start_ry = l2_geodata_core::region_y_of(from.1);
        let end_rx = l2_geodata_core::region_x_of(to.0);
        let end_ry = l2_geodata_core::region_y_of(to.1);
        let mut can_walk = !self.world.fail_closed_missing_regions();
        let mut end_pos = if can_walk { to } else { from };
        if self.ensure_region_inner(start_rx, start_ry, false)
            && self.ensure_region_inner(end_rx, end_ry, false)
        {
            for _ in 0..16 {
                match self.world.walk_straight_floating(
                    f64::from(from.0),
                    f64::from(from.1),
                    f64::from(from.2),
                    f64::from(to.0),
                    f64::from(to.1),
                    f64::from(to.2),
                    surface_height,
                    barriers,
                ) {
                    l2_geodata_core::WalkStraightOutcome::Result {
                        reached,
                        stop_cx,
                        stop_cy,
                        stop_cz,
                    } => {
                        can_walk = reached;
                        if !reached {
                            end_pos = (
                                stop_cx.saturating_mul(16).saturating_add(8),
                                stop_cy.saturating_mul(16).saturating_add(8),
                                super::f64_to_i32(stop_cz),
                            );
                        }
                        break;
                    }
                    l2_geodata_core::WalkStraightOutcome::NeedRegion(rx, ry) => {
                        if !self.ensure_region_inner(rx, ry, false) {
                            break;
                        }
                    }
                }
            }
        }
        (can_walk, end_pos)
    }

    fn hybrid_walk_straight_floating_end_inner(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        surface_height: Option<f64>,
        crossed: &[(i32, i32, f64, f64)],
        barriers: DynamicBarriers<'_>,
    ) -> (bool, (i32, i32, i32)) {
        let seabed_at = |geo: &Self, x: i32, y: i32, raw_z: f64| -> Option<f64> {
            let rx = l2_geodata_core::region_x_of(x);
            let ry = l2_geodata_core::region_y_of(y);
            if let Some(region) = geo.l2g2.get_region(rx, ry) {
                region
                    .floor_z_server(x as f32, y as f32, raw_z as f32, 0.0)
                    .map(|(z, _)| f64::from(z))
            } else {
                geo.world
                    .floor_z(x, y, raw_z.round() as i32)
                    .map(f64::from)
            }
        };
        let clamp_z = |geo: &Self, x: i32, y: i32, raw: f64| {
            let Some(sh) = surface_height.filter(|sh| sh.is_finite()) else {
                return raw;
            };
            let clamped = raw.min(sh);
            // On `RWV1 -> .l2j` crossings where `.l2j` `surface_height` sits 26u lower
            // than `RWV1`, never push `fz`/`tz` beneath a shallow seabed under `raw`.
            match seabed_at(geo, x, y, raw) {
                Some(bed) if clamped < bed && raw >= bed => {
                    let safe_min = (bed + 1.0).min(raw);
                    clamped.max(safe_min)
                }
                _ => clamped,
            }
        };
        let fx = f64::from(from.0);
        let fy = f64::from(from.1);
        let raw_fz = f64::from(from.2);
        let raw_tz = f64::from(to.2);
        let fz = clamp_z(self, from.0, from.1, raw_fz);
        let tx = f64::from(to.0);
        let ty = f64::from(to.1);
        let tz = clamp_z(self, to.0, to.1, raw_tz);
        let clamped_from = (from.0, from.1, fz.round() as i32);
        let clamped_to = (to.0, to.1, tz.round() as i32);
        if self
            .world
            .dynamic_barriers_block_segment(fx, fy, fz, tx, ty, tz, barriers, false)
            || self.world.virtual_obstacles_block_segment(fx, fy, tx, ty)
        {
            return (false, clamped_from);
        }
        let seg_len = (tx - fx).hypot(ty - fy).max(1.0);
        let fail_closed = self.world.fail_closed_missing_regions();
        let mut last_ok = clamped_from;
        let probe_h = (self.l2g2.min_walk_clearance() * 0.5).clamp(4.0, 23.0);
        for (idx, &(rx, ry, t0, t1)) in crossed.iter().enumerate() {
            let eps_t = (1.0 / seg_len).min((t1 - t0) * 0.25);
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
            if let Some(region) = self.l2g2.get_region(rx, ry) {
                // Keep interpolated `RWV1` endpoints above a shallow seabed when
                // `.l2j` `surface_height` drops below the shelf, without lifting
                // past the un-clamped ray height (preserves real walls/cliffs).
                let mut rp0 = p0;
                let mut rp1 = p1;
                for (pt, t_val) in [(&mut rp0, a_t), (&mut rp1, b_t)] {
                    let orig_z = raw_fz + (raw_tz - raw_fz) * t_val;
                    if let Some((bed, _)) =
                        region.floor_z_server(pt[0], pt[1], orig_z as f32, 0.0)
                    {
                        let bed_f = f64::from(bed);
                        if f64::from(pt[2]) < bed_f && orig_z >= bed_f {
                            pt[2] = (bed_f + 1.0).min(orig_z) as f32;
                        }
                    }
                }
                if let Some(stop) = L2g2Backend::trace_floating_region_server(
                    region,
                    rp0,
                    rp1,
                    surface_height,
                    probe_h,
                ) {
                    return (false, stop);
                }
                last_ok = (rp1[0].round() as i32, rp1[1].round() as i32, rp1[2].round() as i32);
            } else if self.ensure_region_inner(rx, ry, false) {
                let mut ok = !fail_closed;
                let mut stop_pos = last_ok;
                for _ in 0..8 {
                    match self.world.walk_straight_floating(
                        f64::from(p0[0]),
                        f64::from(p0[1]),
                        f64::from(p0[2]),
                        f64::from(p1[0]),
                        f64::from(p1[1]),
                        f64::from(p1[2]),
                        surface_height,
                        barriers,
                    ) {
                        l2_geodata_core::WalkStraightOutcome::Result {
                            reached,
                            stop_cx,
                            stop_cy,
                            stop_cz,
                        } => {
                            ok = reached;
                            stop_pos = if reached {
                                (p1[0].round() as i32, p1[1].round() as i32, p1[2].round() as i32)
                            } else {
                                (
                                    stop_cx.saturating_mul(16).saturating_add(8),
                                    stop_cy.saturating_mul(16).saturating_add(8),
                                    super::f64_to_i32(stop_cz),
                                )
                            };
                            break;
                        }
                        l2_geodata_core::WalkStraightOutcome::NeedRegion(nrx, nry) => {
                            if !self.ensure_region_inner(nrx, nry, false) {
                                break;
                            }
                        }
                    }
                }
                if !ok {
                    return (false, stop_pos);
                }
                last_ok = stop_pos;
            } else if fail_closed {
                return (false, last_ok);
            } else {
                last_ok = (p1[0].round() as i32, p1[1].round() as i32, p1[2].round() as i32);
            }
        }
        (true, clamped_to)
    }

    /// Bidirectional straight-walk validation (`MoveStraightTest` both ways).
    pub(super) fn can_walk_straight_bidirectional(
        &mut self,
        a: (i32, i32, i32),
        b: (i32, i32, i32),
    ) -> bool {
        self.can_walk_straight(a, b) && self.can_walk_straight(b, a)
    }

    /// `GetTestPos`: probes up to 11 random cells inside region `(rx, ry)` for a
    /// `±16u` flat stand position.
    #[allow(dead_code)]
    pub(super) fn get_test_pos<R: FnMut() -> u32>(
        &mut self,
        rx: i32,
        ry: i32,
        fallback_z: i32,
        next_roll: R,
    ) -> Option<(i32, i32, i32)> {
        if !self.ensure_region(rx, ry) {
            return None;
        }
        self.world.get_test_pos(rx, ry, fallback_z, next_roll)
    }

    /// Returns whether `(x, y, query_z)` is flat (`|dz| < 16`) across all 8 neighbors.
    #[allow(dead_code)]
    pub(super) fn is_flat_cell_16u(&mut self, x: i32, y: i32, query_z: i32) -> Option<bool> {
        let rx = (x >> 15) + 20;
        let ry = (y >> 15) + 18;
        if !self.ensure_region(rx, ry) {
            return None;
        }
        self.world.is_flat_cell_16u(x, y, query_z)
    }

    /// Stamps `STATIC_FIELD_WATER` metadata across every loaded region intersecting each water
    /// zone's exact bounding box, ignoring unloaded regions and dry cells outside `[min_z, max_z]`.
    /// Also retains `zones` so lazy-loaded `.l2j` regions are stamped automatically.
    pub(super) fn stamp_water_zone_static_fields(
        &mut self,
        zones: &[l2_world_data::zones::WaterZone],
    ) -> usize {
        self.water_zones = zones.to_vec();
        let mut marked = 0usize;
        for z in zones {
            let (min_x, raw_max_x) = (z.min_x.min(z.max_x), z.min_x.max(z.max_x));
            let (min_y, raw_max_y) = (z.min_y.min(z.max_y), z.min_y.max(z.max_y));
            let (max_x, max_y) = match z.shape {
                l2_world_data::zones::WaterZoneShape::Cuboid => (raw_max_x, raw_max_y),
                l2_world_data::zones::WaterZoneShape::NPoly => {
                    if raw_max_x == i32::MIN || raw_max_y == i32::MIN {
                        continue;
                    }
                    (raw_max_x - 1, raw_max_y - 1)
                }
            };
            if max_x < min_x || max_y < min_y {
                continue;
            }
            let rx_min = (min_x >> 15) + l2_geodata_core::REGION_OFFSET_X;
            let rx_max = (max_x >> 15) + l2_geodata_core::REGION_OFFSET_X;
            let ry_min = (min_y >> 15) + l2_geodata_core::REGION_OFFSET_Y;
            let ry_max = (max_y >> 15) + l2_geodata_core::REGION_OFFSET_Y;
            for rx in rx_min..=rx_max {
                for ry in ry_min..=ry_max {
                    let r_min_x = (rx - l2_geodata_core::REGION_OFFSET_X) << 15;
                    let r_max_x = r_min_x + 32_767;
                    let r_min_y = (ry - l2_geodata_core::REGION_OFFSET_Y) << 15;
                    let r_max_y = r_min_y + 32_767;
                    if !self.world.has_loaded_region(r_min_x, r_min_y) {
                        continue;
                    }
                    marked += self.world.register_static_water_box(
                        min_x.max(r_min_x),
                        min_y.max(r_min_y),
                        max_x.min(r_max_x),
                        max_y.min(r_max_y),
                        z.min_z,
                        z.max_z,
                        true,
                        0x01,
                    );
                }
            }
        }
        marked
    }

    fn stamp_water_zones_for_region(&mut self, rx: i32, ry: i32) {
        if self.water_zones.is_empty() {
            return;
        }
        let r_min_x = (rx - l2_geodata_core::REGION_OFFSET_X) << 15;
        let r_max_x = r_min_x + 32_767;
        let r_min_y = (ry - l2_geodata_core::REGION_OFFSET_Y) << 15;
        let r_max_y = r_min_y + 32_767;
        for z in &self.water_zones {
            let (min_x, raw_max_x) = (z.min_x.min(z.max_x), z.min_x.max(z.max_x));
            let (min_y, raw_max_y) = (z.min_y.min(z.max_y), z.min_y.max(z.max_y));
            let (max_x, max_y) = match z.shape {
                l2_world_data::zones::WaterZoneShape::Cuboid => (raw_max_x, raw_max_y),
                l2_world_data::zones::WaterZoneShape::NPoly => {
                    if raw_max_x == i32::MIN || raw_max_y == i32::MIN {
                        continue;
                    }
                    (raw_max_x - 1, raw_max_y - 1)
                }
            };
            if max_x < r_min_x || min_x > r_max_x || max_y < r_min_y || min_y > r_max_y {
                continue;
            }
            let _ = self.world.register_static_water_box(
                min_x.max(r_min_x),
                min_y.max(r_min_y),
                max_x.min(r_max_x),
                max_y.min(r_max_y),
                z.min_z,
                z.max_z,
                true,
                0x01,
            );
        }
    }

    /// Returns `true` when `(x, y, z)` lies strictly inside a stamped static water box
    /// (`.l2j`) or a loaded `.l2g2` `RWV1` water volume (`raw_z + SERVER_Z_OFFSET`).
    pub(super) fn is_in_static_water(&self, x: i32, y: i32, z: i32) -> bool {
        if self.format == GeodataFormat::L2g2 {
            let rx = l2_geodata_core::region_x_of(x);
            let ry = l2_geodata_core::region_y_of(y);
            if let Some(region) = self.l2g2.get_region(rx, ry)
                && region.water_volumes().is_some()
            {
                return region
                    .water_volume_at_server(x as f32, y as f32, z as f32)
                    .is_some();
            }
        }
        self.world.is_in_static_water(x, y, z)
    }

    /// Returns static water zone bounds `(min_z, max_z)` stamped at exact `(x, y)`, if any.
    pub(super) fn static_water_bounds_at(&self, x: i32, y: i32) -> Option<(i16, i16)> {
        self.world.static_water_bounds_at(x, y)
    }

    /// `GetPassingPosOnSight`: checks straight-line walk within `4096u`, then
    /// tests the 10-slot sight history ring for a mutually visible stepping stone,
    /// and finally falls back to a bounded 1,000-node A* search.
    pub(super) fn find_passing_pos_on_sight(
        &mut self,
        from: (i32, i32, i32),
        to: (i32, i32, i32),
        sight_ring: &l2_hot_world_core::npc_ai::SightPosRing,
    ) -> Option<(i32, i32, i32)> {
        use l2_hot_world_core::npc_ai::{
            PASSING_POS_MAX_SIGHT_DIST, PASSING_POS_PATHFIND_MAX_NODES,
        };
        let dist_3d = |a: (i32, i32, i32), b: (i32, i32, i32)| -> f64 {
            let dx = f64::from(b.0 - a.0);
            let dy = f64::from(b.1 - a.1);
            let dz = f64::from(b.2 - a.2);
            (dx * dx + dy * dy + dz * dz).sqrt()
        };
        if dist_3d(from, to) <= PASSING_POS_MAX_SIGHT_DIST && self.can_walk_straight(from, to) {
            return Some(to);
        }
        for stone in sight_ring.iter_recent() {
            if stone == from {
                continue;
            }
            if dist_3d(from, stone) <= PASSING_POS_MAX_SIGHT_DIST
                && dist_3d(stone, to) <= PASSING_POS_MAX_SIGHT_DIST
                && self.can_walk_straight(from, stone)
                && self.can_walk_straight(stone, to)
            {
                return Some(stone);
            }
        }
        let path = self.find_path_with_options(
            from,
            to,
            PASSING_POS_PATHFIND_MAX_NODES,
            48.0,
            128.0,
        )?;
        path.into_iter().find(|&pt| pt != from)
    }
}

/// Hydrates all Garden of Eva timed doors (`800_000..=899_999`) from `world_data`
/// and starts the 420s auto-open/close cycle in the `Open` state to avoid boot lockout.
pub(super) fn hydrate_garden_of_eva_doors(
    world_data: &LoadedWorldData,
    npc_world: &mut NpcWorld,
    geodata: &mut NativeGeodata,
    now_ms: u64,
) {
    npc_world.garden_of_eva_doors.clear();
    if world_data.garden_of_eva_doors.is_empty() {
        npc_world.garden_of_eva_cycle = GardenDoorCycle::inactive();
        geodata.set_garden_closed(false);
        return;
    }
    let mut next_oid = INITIAL_GOE_DOOR_OBJECT_ID;
    let mut bounds_list = Vec::with_capacity(world_data.garden_of_eva_doors.len());
    let mut auto_open_ms = l2_geodata_core::GARDEN_OF_EVA_CYCLE_MS;
    let mut auto_close_ms = l2_geodata_core::GARDEN_OF_EVA_CYCLE_MS;
    for (idx, def) in world_data.garden_of_eva_doors.iter().enumerate() {
        if next_oid > MAX_GOE_DOOR_OBJECT_ID {
            eprintln!("garden_of_eva_doors: object ID pool exhausted at {next_oid}");
            break;
        }
        if idx == 0 {
            auto_open_ms = def.auto_open_delay_ms;
            auto_close_ms = def.auto_close_delay_ms;
        }
        let oid = next_oid;
        next_oid = next_oid.saturating_add(1);
        bounds_list.push(def.bounds);
        npc_world.garden_of_eva_doors.insert(
            oid,
            GardenOfEvaDoorState {
                object_id: oid,
                door_id: def.id,
                x: f64::from(def.loc_x),
                y: f64::from(def.loc_y),
                z: f64::from(def.loc_z),
                max_hp: def.max_hp,
                open: true,
            },
        );
    }
    npc_world.garden_of_eva_cycle = GardenDoorCycle::new(true, auto_open_ms, auto_close_ms, now_ms);
    let closed = npc_world.garden_of_eva_cycle.is_closed();
    geodata.hydrate_garden_of_eva_barriers(bounds_list, closed);
}

/// Syncs Garden of Eva doors into/out of a player's AOI via `DoorInfo` (`0x4c`)
/// and `DeleteObject` (`0x12`), kept separate from siege and clan-hall doors.
pub(super) fn sync_garden_of_eva_door_aoi(
    state: &mut WorldState,
    conn_id: u64,
    px: f64,
    py: f64,
    pz: f64,
    aoi_radius: f64,
    outbound: &mut Vec<OutboundCmd>,
) {
    if state.npc_world.garden_of_eva_doors.is_empty() {
        return;
    }
    let radius_sq = aoi_radius * aoi_radius;
    let mut arrived = Vec::new();
    let mut departed = Vec::new();
    let Some(session) = state.sessions.get(&conn_id) else {
        return;
    };
    for door in state.npc_world.garden_of_eva_doors.values() {
        let dx = door.x - px;
        let dy = door.y - py;
        let dz = (door.z - pz).abs();
        let in_range = dx * dx + dy * dy <= radius_sq && dz <= 1200.0;
        let known = session.known_goe_doors.contains(&door.object_id);
        if in_range && !known {
            arrived.push(door.clone());
        } else if !in_range && known {
            departed.push(door.object_id);
        }
    }
    for door in arrived {
        let max_hp = i32::try_from(door.max_hp.clamp(0, i64::from(i32::MAX))).unwrap_or(i32::MAX);
        let pkt = encode_door_info(door.object_id as i32, door.door_id as i32);
        let status = encode_door_status_update(
            door.object_id as i32,
            door.open,
            0,
            false,
            door.door_id as i32,
            max_hp,
            max_hp,
        );
        queue_send(&mut state.sessions, conn_id, &pkt, outbound);
        queue_send(&mut state.sessions, conn_id, &status, outbound);
        if let Some(s) = state.sessions.get_mut(&conn_id) {
            s.known_goe_doors.insert(door.object_id);
        }
    }
    for oid in departed {
        let del = encode_delete_ob(oid as i32);
        queue_send(&mut state.sessions, conn_id, &del, outbound);
        if let Some(s) = state.sessions.get_mut(&conn_id) {
            s.known_goe_doors.remove(&oid);
        }
    }
}

/// Advances the Garden of Eva 420s door cycle; on flip updates `SharedDynamicBarriers`
/// lock-free and broadcasts `DoorStatusUpdate` (`0x4d`) to all viewers knowing each door.
pub(super) fn tick_garden_of_eva_doors(
    state: &mut WorldState,
    now_ms: u64,
    outbound: &mut Vec<OutboundCmd>,
) -> bool {
    let Some(new_state) = state.npc_world.garden_of_eva_cycle.tick(now_ms) else {
        return false;
    };
    let open = new_state == GardenDoorState::Open;
    state.geodata.set_garden_closed(!open);
    let mut packets = Vec::with_capacity(state.npc_world.garden_of_eva_doors.len());
    for door in state.npc_world.garden_of_eva_doors.values_mut() {
        door.open = open;
        let max_hp = i32::try_from(door.max_hp.clamp(0, i64::from(i32::MAX))).unwrap_or(i32::MAX);
        let pkt = encode_door_status_update(
            door.object_id as i32,
            open,
            0,
            false,
            door.door_id as i32,
            max_hp,
            max_hp,
        );
        packets.push((door.object_id, pkt));
    }
    for (oid, pkt) in packets {
        for (&cid, session) in state.sessions.iter_mut() {
            if session.phase != ConnPhase::InWorld || !session.known_goe_doors.contains(&oid) {
                continue;
            }
            if let Some(framed) = session.frame_outbound(&pkt) {
                outbound.push(OutboundCmd::Send(cid, framed));
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat_region(z: i16) -> (Vec<i32>, Vec<u8>) {
        let index = vec![0i32; BLOCKS];
        let zb = z.to_le_bytes();
        let bytes = vec![0u8, zb[0], zb[1]];
        (index, bytes)
    }

    fn flat_region_with_wall_block(
        floor_z: i16,
        wall_z: i16,
        wall_x: i32,
        wall_y: i32,
    ) -> (Vec<i32>, Vec<u8>) {
        let mut index = vec![0i32; BLOCKS];
        let fz = floor_z.to_le_bytes();
        let wz = wall_z.to_le_bytes();
        let bytes = vec![0u8, fz[0], fz[1], 0u8, wz[0], wz[1]];
        let block_x = (wall_x >> 7) as usize;
        let block_y = (wall_y >> 7) as usize;
        index[(block_x << 8) + block_y] = 3;
        (index, bytes)
    }

    #[test]
    fn floor_z_has_region_and_line_of_sight() {
        let mut geo = NativeGeodata::new(PathBuf::from("/nonexistent-geodata-dir"));
        // Missing region returns false for has_region_for, None for floor_z, and true for LOS.
        assert!(!geo.has_region_for(100, 100));
        assert_eq!(geo.floor_z(100, 100, 0), None);
        assert!(geo.has_line_of_sight((100, 100, 0), (500, 100, 0)));
        // Out-of-bounds region indices are rejected without polluting `missing`.
        assert!(!geo.ensure_region(-1, 18));
        assert!(!geo.ensure_region(41, 18));
        assert!(!geo.ensure_region(20, -1));
        assert!(!geo.ensure_region(20, 41));
        assert!(!geo.missing.contains(&(-1, 18)));
        assert!(!geo.missing.contains(&(41, 18)));

        // Flat region at z = -200 covers (0..32768, 0..32768) => (20, 18).
        let (idx, bytes) = flat_region(-200);
        geo.register_test_region(20, 18, idx, bytes).unwrap();
        assert!(geo.has_region_for(100, 100));
        assert_eq!(geo.floor_z(100, 100, -150), Some(-200));
        assert!(geo.has_line_of_sight((100, 100, -200), (600, 100, -200)));

        // Raise a wall block at world x in [256, 384), y in [0, 128) to z = 200 -> blocks LOS.
        let (widx, wbytes) = flat_region_with_wall_block(-200, 200, 300, 100);
        geo.register_test_region(20, 18, widx, wbytes).unwrap();
        assert_eq!(geo.floor_z(300, 100, 180), Some(200));
        assert!(!geo.has_line_of_sight((100, 100, -200), (600, 100, -200)));
        // Unobstructed parallel line stays clear.
        assert!(geo.has_line_of_sight((100, 400, -200), (600, 400, -200)));
    }

    #[test]
    fn is_walkable_stand_point_and_shared_cache() {
        let mut geo1 = NativeGeodata::new(PathBuf::from("/nonexistent-geodata-dir"));
        // Missing region gracefully returns true (Mode B).
        assert!(geo1.is_walkable_stand_point(100, 100, -200));
        // Talking Island obelisk interior rejected even without .l2j region file.
        assert!(!geo1.is_walkable_stand_point(-84260, 242980, -3730));
        assert!(geo1.is_walkable_stand_point(-84600, 244300, -3730));

        // Cliff / Z-mismatch (incl. extreme i32::MIN overflow safety) rejected when region is loaded.
        let (idx, bytes) = flat_region(-200);
        let cache = geo1.shared_cache();
        let region = Arc::new(RegionData::new(idx, bytes).unwrap());
        cache.lock().unwrap().insert((20, 18), Arc::clone(&region));

        let mut geo2 =
            NativeGeodata::new_with_cache(PathBuf::from("/nonexistent-geodata-dir"), cache);
        assert!(geo2.has_region_for(100, 100));
        assert!(geo2.is_walkable_stand_point(100, 100, -200));
        assert!(!geo2.is_walkable_stand_point(100, 100, 200));
        assert!(!geo2.is_walkable_stand_point(100, 100, i32::MIN));

        // Closed cell (nswe == 0) in a complex block (type 1) rejected while neighboring open cell passes.
        let mut c_index = vec![0i32; BLOCKS];
        // Block 0 = flat floor at z=-200 (nswe=0xf), block (1,0) = complex block of 64 cells all nswe=0.
        let mut c_bytes = vec![0u8, (-200i16).to_le_bytes()[0], (-200i16).to_le_bytes()[1]];
        c_index[1 << 8] = c_bytes.len() as i32;
        c_bytes.push(1u8); // complex block
        let closed_cell: i16 = (-200i16) << 1; // nswe = 0
        for _ in 0..64 {
            c_bytes.extend_from_slice(&closed_cell.to_le_bytes());
        }
        geo2.register_test_region(20, 18, c_index, c_bytes).unwrap();
        assert!(geo2.is_walkable_stand_point(64, 64, -200));
        assert!(!geo2.is_walkable_stand_point(128 + 64, 64, -200));

        // Non-TI virtual obstacle registered on GeodataWorld is also enforced.
        geo2.world
            .set_region_obstacles(
                20,
                18,
                vec![ObstacleShape::Circle {
                    x: 64.0,
                    y: 64.0,
                    r_sq: 100.0,
                }],
            )
            .unwrap();
        assert!(!geo2.is_walkable_stand_point(64, 64, -200));
    }

    #[test]
    fn nearest_walkable_point_snaps_off_wall_and_respects_loaded_regions() {
        let mut geo = NativeGeodata::new(PathBuf::from("/nonexistent-geodata-dir"));
        // Build region (20, 18) with floor z=-200 and a closed complex-block (nswe=0)
        // wall at block (0, 7) (x=0..127, y=896..1023) plus a 3x3 closed complex wall
        // at blocks (1..=3, 1..=3) (x=128..511, y=128..511) for None testing.
        let mut index = vec![0i32; BLOCKS];
        let fz = (-200i16).to_le_bytes();
        let mut bytes = vec![0u8, fz[0], fz[1]];
        let closed_offset = bytes.len() as i32;
        bytes.push(1u8); // complex block
        let closed_cell: i16 = (-200i16) << 1; // nswe = 0
        for _ in 0..64 {
            bytes.extend_from_slice(&closed_cell.to_le_bytes());
        }
        index[(0usize << 8) + 7] = closed_offset;
        for bx in 1..=3usize {
            for by in 1..=3usize {
                index[(bx << 8) + by] = closed_offset;
            }
        }
        geo.register_test_region(20, 18, index, bytes).unwrap();

        // Border wall at (0, 900, -200) with region (19, 18) unloaded must snap
        // strictly inside loaded region (20, 18) (x >= 0), never into x < 0.
        assert!(!geo.is_walkable_stand_point(0, 900, -200));
        let snapped = geo
            .nearest_walkable_point(0, 900, -200)
            .expect("border wall must snap into loaded region (20, 18)");
        assert!(snapped.0 >= 0, "must not snap across border into unloaded region (got {snapped:?})");
        assert!(geo.has_region_for(snapped.0, snapped.1));
        assert!(geo.is_walkable_stand_point(snapped.0, snapped.1, snapped.2));

        // Open terrain with >128u Z mismatch snaps cleanly to floor_z=-200
        // (no ground-level neighbor within 128u).
        assert_eq!(
            geo.nearest_walkable_point(700, 900, -500),
            Some((700, 900, -200))
        );

        // Raised flat wall block (btype=0, nswe=15, wall_z=200) beside ground=-200
        // must snap OFF the wall down to floor=-200 (never accept wall_z=200).
        let (f_idx, f_bytes) = NativeGeodata::test_region_with_wall_block(-200, 200, 900, 900);
        geo.register_test_region(20, 18, f_idx, f_bytes).unwrap();
        let off_flat_wall = geo
            .nearest_walkable_point(900, 900, -200)
            .expect("flat wall beside ground must snap off wall");
        assert_eq!(off_flat_wall.2, -200, "must snap down to ground=-200, not raised wall_z=200");
        assert!(geo.is_walkable_stand_point(off_flat_wall.0, off_flat_wall.1, off_flat_wall.2));
        // Restore complex-wall fixture for surrounded None assertion below.
        let mut index = vec![0i32; BLOCKS];
        let fz = (-200i16).to_le_bytes();
        let mut bytes = vec![0u8, fz[0], fz[1]];
        let closed_offset = bytes.len() as i32;
        bytes.push(1u8);
        let closed_cell: i16 = (-200i16) << 1;
        for _ in 0..64 {
            bytes.extend_from_slice(&closed_cell.to_le_bytes());
        }
        for bx in 1..=3usize {
            for by in 1..=3usize {
                index[(bx << 8) + by] = closed_offset;
            }
        }
        geo.register_test_region(20, 18, index, bytes).unwrap();

        // Surrounded closed complex-block center returns None (fast-rejects A*).
        assert_eq!(geo.nearest_walkable_point(320, 320, -200), None);

        // Unloaded region outside virtual obstacle returns input verbatim.
        assert_eq!(
            geo.nearest_walkable_point(170_000, 170_000, -3_000),
            Some((170_000, 170_000, -3_000))
        );

        // Unloaded origin inside a virtual obstacle (TI obelisk edge) nudges outside.
        assert!(geo.world.is_in_virtual_obstacle(-83_980, 243_037));
        let escaped = geo
            .nearest_walkable_point(-83_980, 243_037, -3_730)
            .expect("unloaded virtual-obstacle point should nudge outside");
        assert!(!geo.world.is_in_virtual_obstacle(escaped.0, escaped.1));
    }

    #[test]
    fn siege_dynamic_barriers_seal_double_gate_seams_and_sync_across_instances() {
        let mut geo_main = NativeGeodata::new(PathBuf::from("/nonexistent-geodata-dir"));
        let mut geo_worker = NativeGeodata::new_with_shared(
            PathBuf::from("/nonexistent-geodata-dir"),
            geo_main.shared_cache(),
            geo_main.shared_barriers(),
        );
        let (idx, bytes) = flat_region(-2787);
        geo_main.register_test_region(19, 21, idx.clone(), bytes.clone()).unwrap();
        geo_worker.register_test_region(19, 21, idx, bytes).unwrap();
        // Closed Gludio outer gate leaf and center seam (-18350 / -18351) both block LOS on both instances.
        assert!(!geo_main.has_line_of_sight((-18416, 112965, -2787), (-18416, 113165, -2787)));
        assert!(!geo_worker.has_line_of_sight((-18416, 112965, -2787), (-18416, 113165, -2787)));
        // Inner gate 2-unit seam at x=-18113 (between -18114 and -18112) is sealed by +/-1 leaf padding.
        assert!(!geo_main.has_line_of_sight((-18113, 110420, -2535), (-18113, 110620, -2535)));
        assert!(!geo_worker.has_line_of_sight((-18113, 110420, -2535), (-18113, 110620, -2535)));
        // Breaching castle 1 doors on main thread immediately unblocks the worker sharing barriers.
        geo_main.set_siege_mask(1, 0);
        assert!(geo_main.has_line_of_sight((-18416, 112965, -2787), (-18416, 113165, -2787)));
        assert!(geo_worker.has_line_of_sight((-18416, 112965, -2787), (-18416, 113165, -2787)));
        assert!(geo_worker.has_line_of_sight((-18113, 110420, -2535), (-18113, 110620, -2535)));
    }

    #[test]
    fn real_gludio_geodata_blocks_closed_outer_gates_and_wall_cell() {
        let geo_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/Geodata");
        if !geo_dir.join("19_21.l2j").is_file() {
            return;
        }
        let (_, default_masks) = build_siege_castle_barriers();
        let mut geo = NativeGeodata::new(geo_dir);
        // Closed Gludio outer double gates 19210001 (-18416) and 19210002 (-18284) block walk and LOS.
        for x in [-18_416, -18_284] {
            let (reached, end_pos) =
                geo.walk_straight_end((x, 112_980, -2_761), (x, 113_180, -2_761));
            assert!(
                !reached && end_pos.1 <= 113_071,
                "closed Gludio gate at x={x} allowed walk_straight_end: reached={reached} end={end_pos:?}"
            );
            assert!(
                !geo.has_line_of_sight((x, 112_980, -2_761), (x, 113_180, -2_761)),
                "closed Gludio gate at x={x} allowed LOS"
            );
        }
        // Open both outer gate leaves (bits 0 and 1): walk and LOS clear, while stone wall west stays blocked.
        geo.set_siege_mask(1, default_masks[0] & !0b11);
        for x in [-18_416, -18_284] {
            assert!(
                geo.can_walk_straight((x, 112_980, -2_761), (x, 113_180, -2_761)),
                "open Gludio gate at x={x} blocked walk_straight"
            );
            assert!(
                geo.has_line_of_sight((x, 112_980, -2_761), (x, 113_180, -2_761)),
                "open Gludio gate at x={x} blocked LOS"
            );
        }
        // Stone wall west of outer gate (-18496, 113065) has nswe=0 on real 19_21.l2j.
        assert!(geo.is_walkable_stand_point(-18_416, 113_065, -2_761));
        assert!(!geo.is_walkable_stand_point(-18_496, 113_065, -2_768));
        assert!(!geo.can_walk_straight((-18_416, 113_065, -2_761), (-18_496, 113_065, -2_768)));
    }

    #[test]
    fn clan_hall_door_barriers_flip_walk_and_los_on_real_geodata() {
        let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let geo_dir = data_dir.join("Geodata");
        if !geo_dir.join("22_22.l2j").exists() || !geo_dir.join("19_21.l2j").exists() {
            return;
        }
        let world_data = crate::data_loader::LoadedWorldData::load_from_dir(&data_dir)
            .expect("load data dir");
        assert!(
            world_data.clan_hall_doors.len() >= 58,
            "expected >=58 clan hall doors"
        );
        let mut geo_main = NativeGeodata::new(geo_dir.clone());
        let mut geo_worker_pre = NativeGeodata::new_with_shared(
            geo_dir.clone(),
            geo_main.shared_cache(),
            geo_main.shared_barriers(),
        );
        let open_none = HashMap::new();
        geo_main.hydrate_clan_hall_barriers(&world_data.clan_hall_doors, &open_none);
        assert_eq!(geo_main.clan_hall_bit_by_id.len(), 27, "all 27 clan halls need barriers");
        let mut geo_worker_post = NativeGeodata::new_with_shared(
            geo_dir,
            geo_main.shared_cache(),
            geo_main.shared_barriers(),
        );
        assert!(
            geo_worker_post.ch_barriers_synced,
            "worker created after hydration must sync clan hall barriers in new_with_shared"
        );
        assert!(
            !geo_worker_pre.ch_barriers_synced,
            "pre-hydration worker starts unsynced and must lazily sync on first query"
        );

        // Giran Mithril Chamber (hall 44) on real 22_22.l2j: outside (83664,145328) -> inside (83536,145328).
        let g_out = (83_664, 145_328, -3_392);
        let g_in = (83_536, 145_328, -3_392);
        let crosses_ch44_door = |path: &[(i32, i32, i32)]| {
            path.windows(2).any(|w| {
                let (a, b) = (w[0], w[1]);
                (a.0 > 83_600 && b.0 <= 83_600) || (a.0 <= 83_600 && b.0 > 83_600)
            })
        };
        assert!(!geo_main.can_walk_straight(g_out, g_in), "closed CH 44 must block walk");
        assert!(!geo_main.has_line_of_sight(g_out, g_in), "closed CH 44 must block LOS");
        assert!(!geo_worker_pre.can_walk_straight(g_out, g_in), "pre-hydration worker must lazily sync and block closed CH 44");
        assert!(geo_worker_pre.ch_barriers_synced, "pre-hydration worker must mark ch_barriers_synced after query");
        assert!(!geo_worker_post.can_walk_straight(g_out, g_in), "post-hydration worker must block closed CH 44");
        if let Some(p) = geo_worker_post.find_path(g_out, g_in) {
            assert!(!crosses_ch44_door(&p), "worker A* routed straight through closed CH 44 doorway: {p:?}");
        }
        geo_main.set_clan_hall_door_open(44, true);
        assert!(geo_main.can_walk_straight(g_out, g_in), "open CH 44 must allow walk");
        assert!(geo_main.has_line_of_sight(g_out, g_in), "open CH 44 must allow LOS");
        assert!(geo_worker_pre.can_walk_straight(g_out, g_in), "pre-hydration worker must observe open CH 44");
        assert!(geo_worker_post.can_walk_straight(g_out, g_in), "post-hydration worker must observe open CH 44");
        assert!(geo_worker_post.find_path(g_out, g_in).is_some(), "worker A* must route through open CH 44 doorway");
        geo_main.set_clan_hall_door_open(44, false);
        assert!(!geo_main.can_walk_straight(g_out, g_in), "re-closed CH 44 must block walk");
        assert!(!geo_main.has_line_of_sight(g_out, g_in), "re-closed CH 44 must block LOS");
        assert!(!geo_worker_post.can_walk_straight(g_out, g_in), "post-hydration worker must observe re-closed CH 44");
        if let Some(p) = geo_worker_post.find_path(g_out, g_in) {
            assert!(!crosses_ch44_door(&p), "worker A* routed through re-closed CH 44 doorway: {p:?}");
        }

        // Gludio Moonstone Hall (hall 22) on real 19_21.l2j: outside (-15952,123792) -> inside (-15952,123664).
        let m_out = (-15_952, 123_792, -3_112);
        let m_in = (-15_952, 123_664, -3_104);
        assert!(!geo_main.can_walk_straight(m_out, m_in), "closed CH 22 must block walk");
        assert!(!geo_main.has_line_of_sight(m_out, m_in), "closed CH 22 must block LOS");
        geo_main.set_clan_hall_door_open(22, true);
        assert!(geo_main.can_walk_straight(m_out, m_in), "open CH 22 must allow walk");
        assert!(geo_main.has_line_of_sight(m_out, m_in), "open CH 22 must allow LOS");
        geo_main.set_clan_hall_door_open(22, false);
        assert!(!geo_main.can_walk_straight(m_out, m_in), "re-closed CH 22 must block walk");
    }


    #[test]
    fn garden_of_eva_doors_sync_barriers_across_threads_and_broadcast_cycle() {
        let (_temp, runtime) = super::super::clan::tests::setup_clan_runtime("garden_of_eva_doors");
        let data_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let world_data = LoadedWorldData::load_from_dir(&data_dir).expect("load data dir");
        assert_eq!(world_data.garden_of_eva_doors.len(), 24);
        let bounds: Vec<[f64; 6]> = world_data.garden_of_eva_doors.iter().map(|d| d.bounds).collect();
        assert_eq!(l2_geodata_core::garden_of_eva_zero_width_walls(&bounds), 1);

        let mut state = runtime.state.lock().unwrap();
        let boot_ms = 1_000u64;
        let mut geo_worker_pre = NativeGeodata::new_with_shared(
            PathBuf::new(),
            state.geodata.shared_cache(),
            state.geodata.shared_barriers(),
        );
        {
            let ws = &mut *state;
            hydrate_garden_of_eva_doors(&world_data, &mut ws.npc_world, &mut ws.geodata, boot_ms);
        }
        assert_eq!(state.npc_world.garden_of_eva_doors.len(), 24);
        assert_eq!(state.npc_world.garden_of_eva_cycle.state(), GardenDoorState::Open);

        let mut geo_worker_post = NativeGeodata::new_with_shared(
            PathBuf::new(),
            state.geodata.shared_cache(),
            state.geodata.shared_barriers(),
        );
        assert!(geo_worker_post.garden_doors_synced);

        // Register flat regions around goe_001 (86226, 247063, -8584).
        let z = -8589i16;
        let zb = z.to_le_bytes();
        let flat = vec![0u8, zb[0], zb[1]];
        let rx = l2_geodata_core::region_x_of(86_226);
        let ry = l2_geodata_core::region_y_of(247_063);
        state.geodata.register_test_region(rx, ry, vec![0i32; 65536], flat.clone()).expect("register main test region");
        geo_worker_pre.register_test_region(rx, ry, vec![0i32; 65536], flat.clone()).expect("register worker_pre test region");
        geo_worker_post.register_test_region(rx, ry, vec![0i32; 65536], flat).expect("register worker_post test region");

        let p_a = (86_025, 247_062, -8_589);
        let p_b = (86_425, 247_062, -8_589);
        assert!(state.geodata.has_line_of_sight(p_a, p_b), "boot Open state must allow LOS");
        assert!(geo_worker_pre.has_line_of_sight(p_a, p_b));
        assert!(geo_worker_pre.garden_doors_synced, "pre-hydration worker must lazily sync");
        assert!(geo_worker_post.has_line_of_sight(p_a, p_b));

        super::super::clan::tests::spawn_clan_player(
            &runtime, &mut state, 1, "headless-goe-1", "HeadlessGoe1", 50,
        );
        super::super::clan::tests::spawn_clan_player(
            &runtime, &mut state, 2, "headless-goe-2", "HeadlessGoe2", 50,
        );

        let mut aoi_out = Vec::new();
        sync_garden_of_eva_door_aoi(&mut state, 1, 86_226.0, 247_063.0, -8_584.0, 2_000.0, &mut aoi_out);
        sync_garden_of_eva_door_aoi(&mut state, 2, 0.0, 0.0, 0.0, 2_000.0, &mut aoi_out);
        let goe_001_oid = state
            .npc_world
            .garden_of_eva_doors
            .values()
            .find(|d| d.door_id == 22_250_001)
            .expect("goe_001")
            .object_id;
        assert!(state.sessions[&1].known_goe_doors.contains(&goe_001_oid));
        assert!(state.sessions[&2].known_goe_doors.is_empty());
        let saw_door_info = aoi_out.iter().any(|cmd| match cmd {
            OutboundCmd::Send(1, raw) if raw.len() >= 11 => {
                raw[2] == 0x4c
                    && i32::from_le_bytes([raw[3], raw[4], raw[5], raw[6]]) == goe_001_oid as i32
                    && i32::from_le_bytes([raw[7], raw[8], raw[9], raw[10]]) == 22_250_001
            }
            _ => false,
        });
        assert!(saw_door_info, "expected DoorInfo (0x4c) for goe_001");

        // Negative control: before 420s boundary, nothing flips.
        let mut out_early = Vec::new();
        assert!(!tick_garden_of_eva_doors(&mut state, boot_ms + 419_999, &mut out_early));
        assert!(out_early.is_empty());
        assert!(state.geodata.has_line_of_sight(p_a, p_b));

        // Positive control: at 420s boundary, closes atomically across all threads and broadcasts 0x4d closed (wire 1).
        let mut out_close = Vec::new();
        assert!(tick_garden_of_eva_doors(&mut state, boot_ms + 420_000, &mut out_close));
        assert!(!state.geodata.has_line_of_sight(p_a, p_b), "closed GoE must block main-thread LOS");
        assert!(!geo_worker_pre.has_line_of_sight(p_a, p_b), "closed GoE must block pre-hydration worker");
        assert!(!geo_worker_post.has_line_of_sight(p_a, p_b), "closed GoE must block post-hydration worker");
        let saw_closed = out_close.iter().any(|cmd| match cmd {
            OutboundCmd::Send(1, raw) if raw.len() >= 23 => {
                raw[2] == 0x4d
                    && i32::from_le_bytes([raw[3], raw[4], raw[5], raw[6]]) == goe_001_oid as i32
                    && i32::from_le_bytes([raw[7], raw[8], raw[9], raw[10]]) == 1
                    && i32::from_le_bytes([raw[19], raw[20], raw[21], raw[22]]) == 22_250_001
            }
            _ => false,
        });
        assert!(saw_closed, "expected DoorStatusUpdate (0x4d) closed=1 for viewer 1");
        assert!(
            out_close.iter().all(|cmd| !matches!(cmd, OutboundCmd::Send(2, _))),
            "far viewer must not receive GoE DoorStatusUpdate"
        );

        // Positive control: at 840s boundary, reopens across all threads and broadcasts 0x4d open (wire 0).
        let mut out_open = Vec::new();
        assert!(tick_garden_of_eva_doors(&mut state, boot_ms + 840_000, &mut out_open));
        assert!(state.geodata.has_line_of_sight(p_a, p_b), "reopened GoE must allow main-thread LOS");
        assert!(geo_worker_post.has_line_of_sight(p_a, p_b), "reopened GoE must allow worker LOS");
        let saw_open = out_open.iter().any(|cmd| match cmd {
            OutboundCmd::Send(1, raw) if raw.len() >= 23 => {
                raw[2] == 0x4d
                    && i32::from_le_bytes([raw[3], raw[4], raw[5], raw[6]]) == goe_001_oid as i32
                    && i32::from_le_bytes([raw[7], raw[8], raw[9], raw[10]]) == 0
                    && i32::from_le_bytes([raw[19], raw[20], raw[21], raw[22]]) == 22_250_001
            }
            _ => false,
        });
        assert!(saw_open, "expected DoorStatusUpdate (0x4d) open=0 for viewer 1");

        // Departing AOI emits DeleteObject (0x12) and clears known_goe_doors.
        let mut out_depart = Vec::new();
        sync_garden_of_eva_door_aoi(&mut state, 1, 0.0, 0.0, 0.0, 2_000.0, &mut out_depart);
        assert!(state.sessions[&1].known_goe_doors.is_empty());
        assert!(out_depart.iter().any(|cmd| match cmd {
            OutboundCmd::Send(1, raw) if raw.len() >= 7 => {
                raw[2] == 0x12 && i32::from_le_bytes([raw[3], raw[4], raw[5], raw[6]]) == goe_001_oid as i32
            }
            _ => false,
        }));
    }

    #[test]
    fn stamp_water_zone_checks_middle_regions_and_excludes_dry_cells_above_max_z() {
        let mut geo = NativeGeodata::new(std::path::PathBuf::new());
        // Load ONLY middle region (21, 18) -> world x in [32768, 65535], y in [0, 32767].
        // Leave corner regions (20, 18) and (22, 18) unloaded.
        let mut index = vec![0i32; BLOCKS];
        // Block (0, 0) = flat floor at z=-200 (inside water [-300, -100]).
        let wet_z = (-200i16).to_le_bytes();
        // Block (1, 0) = dry raised floor at z=50 (above max_z=-100).
        let dry_z = (50i16).to_le_bytes();
        let bytes = vec![0u8, wet_z[0], wet_z[1], 0u8, dry_z[0], dry_z[1]];
        index[256] = 3; // block (1, 0)
        geo.register_test_region(21, 18, index, bytes).unwrap();

        let zone = l2_world_data::zones::WaterZone {
            id: 99,
            shape: l2_world_data::zones::WaterZoneShape::Cuboid,
            min_x: 0,      // unloaded region (20, 18)
            max_x: 70_000, // unloaded region (22, 18)
            min_y: 0,
            max_y: 120,
            min_z: -300,
            max_z: -100,
        };
        let marked = geo.stamp_water_zone_static_fields(&[zone]);
        assert!(marked > 0, "middle loaded region must be stamped even when corners are unloaded");
        assert_eq!(geo.static_water_bounds_at(32_776, 8), Some((-300, -100)));
        assert_eq!(
            geo.static_water_bounds_at(32_768 + 128 + 8, 8),
            None,
            "dry terrain above max_z must not be stamped as water"
        );
    }

    #[test]
    fn world_door_barriers_register_and_toggle_zaken_toi_and_spa_agit() {
        let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let geo_dir = data_dir.join("Geodata");
        if !geo_dir.join("21_24.l2j").exists()
            || !geo_dir.join("23_18.l2j").exists()
            || !geo_dir.join("24_14.l2j").exists()
        {
            return;
        }
        let world_data = LoadedWorldData::load_from_dir(&data_dir).expect("load data dir");
        let mut geo_main = NativeGeodata::new(geo_dir.clone());
        let mut geo_worker_pre = NativeGeodata::new_with_shared(
            geo_dir.clone(),
            geo_main.shared_cache(),
            geo_main.shared_barriers(),
        );
        geo_main.hydrate_clan_hall_barriers_with_sepulcher(
            &world_data.clan_hall_doors,
            &HashMap::new(),
            &world_data.world_doors,
        );
        let mut geo_worker_post = NativeGeodata::new_with_shared(
            geo_dir,
            geo_main.shared_cache(),
            geo_main.shared_barriers(),
        );
        assert_eq!(geo_main.clan_hall_bit_by_id.len(), 27);
        assert_eq!(
            geo_main.world_door_bit_by_id.len(),
            72,
            "expected all 72 cataloged world doors (27 clan halls + 72 world doors = 99/128 bits)"
        );
        for did in [
            20_210_001u32,
            21_210_001,
            21_210_002,
            21_240_006,
            22_170_001,
            22_170_004,
            23_180_005,
            23_180_006,
            24_140_003,
            24_140_004,
            24_190_001,
            24_210_004,
            24_210_005,
            24_210_006,
            25_170_001,
            25_170_006,
        ] {
            assert!(
                geo_main.world_door_bit_by_id.contains_key(&did),
                "missing barrier bit for world door {did}"
            );
        }
        // High-word bits (>= 64) are live without truncation.
        let (_, _, initial_mask) = geo_main.barrier_snapshot();
        for did in [21_240_006u32, 23_180_005, 23_180_006, 24_140_003, 24_140_004, 25_170_006] {
            let bit = geo_main.world_door_bit_by_id[&did];
            assert!(bit >= 64, "expected door {did} in high u128 word, got bit {bit}");
            assert_ne!(initial_mask & (1u128 << bit), 0, "closed door {did} bit {bit} must be set");
        }
        // Colosseum doors default open -> barrier bit starts clear.
        for did in 24_190_001u32..=24_190_004 {
            let bit = geo_main.world_door_bit_by_id[&did];
            assert_eq!(initial_mask & (1u128 << bit), 0, "colosseum door {did} must start open");
        }
        // Negative control: unknown world door ID is absent from the barrier map.
        assert!(!geo_main.world_door_bit_by_id.contains_key(&99_999_999));

        // 1) Zaken Devil_006 (21240006) on real 21_24.l2j (corridor floor z=-3224).
        let z_west = (52_360, 219_103, -3_224);
        let z_east = (52_488, 219_103, -3_224);
        assert!(!geo_main.can_walk_straight(z_west, z_east));
        assert!(!geo_main.has_line_of_sight(z_west, z_east));
        assert!(!geo_worker_pre.has_line_of_sight(z_west, z_east));
        assert!(!geo_worker_post.can_walk_straight(z_west, z_east));

        // 2) ToI 11F hubris_11F_002 (23180005) & hubris_11F_001 (23180006) diagonal doors on real 23_18.l2j.
        let t5_sw = (113_280, 15_824, 6_992);
        let t5_ne = (113_312, 15_792, 6_992);
        let t_sw = (113_312, 15_856, 6_992);
        let t_ne = (113_344, 15_824, 6_992);
        assert!(!geo_main.can_walk_straight(t5_sw, t5_ne));
        assert!(!geo_main.has_line_of_sight(t5_sw, t5_ne));
        assert!(!geo_main.can_walk_straight(t_sw, t_ne));
        assert!(!geo_main.has_line_of_sight(t_sw, t_ne));
        let t5_bit = geo_main.world_door_bit_by_id[&23_180_005];
        geo_main.set_world_door_open(23_180_005, true);
        assert_eq!(geo_main.barrier_snapshot().2 & (1u128 << t5_bit), 0);
        assert!(geo_main.can_walk_straight(t5_sw, t5_ne));
        assert!(geo_main.has_line_of_sight(t5_sw, t5_ne));
        assert!(!geo_main.can_walk_straight(t_sw, t_ne), "opening 23180005 must keep 23180006 closed");
        geo_main.set_world_door_open(23_180_005, false);
        assert_ne!(geo_main.barrier_snapshot().2 & (1u128 << t5_bit), 0);
        assert!(!geo_main.can_walk_straight(t5_sw, t5_ne));
        assert!(!geo_main.has_line_of_sight(t5_sw, t5_ne));

        // Opening Zaken Devil_006 unblocks Zaken across shared workers without unblocking ToI 11F.
        geo_main.set_world_door_open(21_240_006, true);
        assert!(geo_main.can_walk_straight(z_west, z_east));
        assert!(geo_main.has_line_of_sight(z_west, z_east));
        assert!(geo_worker_pre.has_line_of_sight(z_west, z_east));
        assert!(geo_worker_post.can_walk_straight(z_west, z_east));
        assert!(!geo_main.can_walk_straight(t_sw, t_ne), "independent mask bit must keep 23180006 closed");
        geo_main.set_world_door_open(21_240_006, false);
        assert!(!geo_main.can_walk_straight(z_west, z_east));
        assert!(!geo_main.has_line_of_sight(z_west, z_east));

        // Toggle ToI 11F open -> re-close.
        geo_main.set_world_door_open(23_180_006, true);
        assert!(geo_main.can_walk_straight(t_sw, t_ne));
        assert!(geo_main.has_line_of_sight(t_sw, t_ne));
        geo_main.set_world_door_open(23_180_006, false);
        assert!(!geo_main.can_walk_straight(t_sw, t_ne));
        assert!(!geo_main.has_line_of_sight(t_sw, t_ne));

        // 3) Hot Springs agit diagonal double-leaf pair 24140003 & 24140004 on real 24_14.l2j.
        let s1_a = (141_168, -124_336, -1_864);
        let s1_b = (141_168, -124_304, -1_864);
        let s2_a = (141_184, -124_336, -1_864);
        let s2_b = (141_216, -124_336, -1_864);
        let seam_a = (141_176, -124_344, -1_864);
        let seam_b = (141_196, -124_324, -1_864);
        assert!(!geo_main.can_walk_straight(s1_a, s1_b));
        assert!(!geo_main.has_line_of_sight(s1_a, s1_b));
        assert!(!geo_main.can_walk_straight(s2_a, s2_b));
        assert!(!geo_main.has_line_of_sight(s2_a, s2_b));
        assert!(!geo_main.has_line_of_sight(seam_a, seam_b));

        geo_main.set_world_door_open(24_140_003, true);
        assert!(geo_main.can_walk_straight(s1_a, s1_b));
        assert!(geo_main.has_line_of_sight(s1_a, s1_b));
        assert!(!geo_main.can_walk_straight(s2_a, s2_b), "opening 24140003 must keep 24140004 closed");
        assert!(!geo_main.has_line_of_sight(seam_a, seam_b), "center seam stays sealed by closed leaf 24140004");

        geo_main.set_world_door_open(24_140_004, true);
        assert!(geo_main.can_walk_straight(s2_a, s2_b));
        assert!(geo_main.has_line_of_sight(s2_a, s2_b));
        assert!(geo_main.has_line_of_sight(seam_a, seam_b));

        geo_main.set_world_door_open(24_140_003, false);
        assert!(!geo_main.has_line_of_sight(seam_a, seam_b), "re-closing 24140003 re-seals center seam");
        geo_main.set_world_door_open(24_140_004, false);
        assert!(!geo_main.can_walk_straight(s1_a, s1_b));
        assert!(!geo_main.can_walk_straight(s2_a, s2_b));

        // 4) Contestable clan hall doors toggle via set_clan_hall_door_open (including high bits >= 64).
        for (hall_id, door_ids) in [
            (21i64, vec![21_210_001u32, 21_210_002]),
            (35, vec![22_170_001, 22_170_002, 22_170_003, 22_170_004]),
            (34, vec![25_170_001, 25_170_002, 25_170_003, 25_170_004, 25_170_005, 25_170_006]),
        ] {
            geo_main.set_clan_hall_door_open(hall_id, true);
            let mask_open = geo_main.barrier_snapshot().2;
            for did in &door_ids {
                let bit = geo_main.world_door_bit_by_id[did];
                assert_eq!(mask_open & (1u128 << bit), 0, "hall {hall_id} door {did} must open");
            }
            geo_main.set_clan_hall_door_open(hall_id, false);
            let mask_closed = geo_main.barrier_snapshot().2;
            for did in &door_ids {
                let bit = geo_main.world_door_bit_by_id[did];
                assert_ne!(mask_closed & (1u128 << bit), 0, "hall {hall_id} door {did} must re-close");
            }
        }

        // Out-of-range / unknown door id toggle is a no-op.
        geo_main.set_world_door_open(99_999_999, true);
        assert!(!geo_main.has_line_of_sight(z_west, z_east));

        // Positive control: open_by_default=true leaves the barrier bit clear at hydration.
        let mut open_door = world_data
            .world_doors
            .iter()
            .find(|d| d.id == 21_240_006)
            .cloned()
            .expect("21240006 in world_doors");
        open_door.open_by_default = true;
        let mut geo_open_default = NativeGeodata::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/Geodata"));
        geo_open_default.hydrate_clan_hall_barriers_with_sepulcher(&[], &HashMap::new(), &[open_door]);
        assert!(geo_open_default.can_walk_straight(z_west, z_east));
        assert!(geo_open_default.has_line_of_sight(z_west, z_east));
    }

    #[test]
    fn dion_smith_l2g2_doorway_floor_and_walk_straight_regression() {
        let Ok(sample_dir) = std::env::var("L2G2_SAMPLE_DIR") else {
            return;
        };
        let dir = PathBuf::from(sample_dir);
        if !dir.join("20_22.l2g2").is_file() {
            return;
        }
        let mut geo = NativeGeodata::new_with_format(dir, GeodataFormat::L2g2);
        // Dion Smith (20_22) doorway center in server frame (raw -3042 + 26 = -3016).
        let door_c = (19_314, 143_022, -3_016);
        let door_w16 = (19_298, 143_022, -3_016);
        let door_e16 = (19_330, 143_022, -3_016);
        let door_n16 = (19_314, 143_006, -3_016);
        let door_s16 = (19_314, 143_038, -3_016);
        let door_s64 = (19_314, 143_086, -3_016);

        // Floor probe must stay on the doorway floor (~-3017), never latch onto the +58.8u lintel (-2957).
        let fz = geo.floor_z(door_c.0, door_c.1, door_c.2).expect("dion doorway floor_z");
        assert!(
            (fz - (-3_017)).abs() <= 4,
            "expected doorway floor near -3017, got {fz}"
        );
        for pt in [door_c, door_w16, door_e16, door_n16, door_s16, door_s64] {
            assert!(
                geo.is_walkable_stand_point(pt.0, pt.1, pt.2),
                "expected Dion Smith doorway point {pt:?} to be walkable"
            );
        }
        // Straight walks out of the threshold must not self-intersect the slightly higher BVH step.
        assert!(
            geo.can_walk_straight(door_c, door_w16),
            "expected door_c -> door_w16 walkable"
        );
        assert!(
            geo.can_walk_straight(door_c, door_e16),
            "expected door_c -> door_e16 walkable"
        );
        // Skill 2025 ceiling check (300u) must still detect the overhead doorway ceiling.
        assert_eq!(
            geo.has_ceiling_within(door_c.0, door_c.1, door_c.2, 300),
            Some(true)
        );
    }

    #[test]
    fn l2g2_walk_straight_floating_uses_bvh_without_l2j_fallback() {
        let Ok(sample_dir) = std::env::var("L2G2_SAMPLE_DIR") else {
            return;
        };
        let dir = PathBuf::from(sample_dir);
        if !dir.join("20_22.l2g2").is_file() {
            return;
        }
        let mut geo = NativeGeodata::new_with_format(dir, GeodataFormat::L2g2);
        // Fail closed so any accidental fallback to absent `.l2j` blocks open-air/open-water motion.
        geo.set_fail_closed_missing_regions(true);
        // Clear open column above Dion Smith doorway ground (no `.l2j` in L2G2_SAMPLE_DIR).
        assert_eq!(
            geo.walk_straight_floating_end((19_314, 143_022, -2_000), (19_414, 143_022, -2_000), None),
            (true, (19_414, 143_022, -2_000))
        );
        // surface_height clamps destination Z without dropping back to `.l2j`.
        assert_eq!(
            geo.walk_straight_floating_end(
                (19_314, 143_022, -2_000),
                (19_414, 143_022, -1_500),
                Some(-1_800.0),
            ),
            (true, (19_414, 143_022, -1_800))
        );
        // Vertical trace across Dion Smith roof (-3016 -> -2600) must hit the static BVH roof.
        let (ok, stop) = geo.walk_straight_floating_end(
            (18_834, 143_118, -2_980),
            (18_834, 143_118, -2_500),
            None,
        );
        assert!(!ok, "Dion Smith roof must block floating segment in L2g2 mode");
        assert!(stop.2 < -2_500, "stop z must stay below roof exit, got {stop:?}");
    }

    #[test]
    fn shared_dynamic_barriers_u128_high_bits_and_no_torn_reads() {
        let shared = Arc::new(SharedDynamicBarriers::from_defaults([0; SIEGE_CASTLE_COUNT]));
        shared.set_clan_hall_bit(5, true);
        shared.set_clan_hall_bit(64, true);
        shared.set_clan_hall_bit(127, true);
        shared.set_clan_hall_bit(128, true); // out-of-range no-op
        assert_eq!(
            shared.snapshot().2,
            (1u128 << 5) | (1u128 << 64) | (1u128 << 127)
        );
        shared.set_clan_hall_bit(64, false);
        assert_eq!(shared.snapshot().2, (1u128 << 5) | (1u128 << 127));

        let both: u128 = (1u128 << 7) | (1u128 << 90);
        shared.set_clan_hall_closed_mask(0);
        let done = Arc::new(AtomicBool::new(false));
        let reader_shared = Arc::clone(&shared);
        let reader_done = Arc::clone(&done);
        let reader = std::thread::spawn(move || {
            let mut reads = 0usize;
            while !reader_done.load(Ordering::Relaxed) || reads < 2_000 {
                let m = reader_shared.snapshot().2;
                assert!(
                    m == 0 || m == both,
                    "observed torn u128 barrier mask: {m:#034x}"
                );
                reads += 1;
            }
        });
        for i in 0..5_000usize {
            shared.set_clan_hall_closed_mask(if i % 2 == 0 { both } else { 0 });
        }
        done.store(true, Ordering::Relaxed);
        reader.join().expect("reader thread");
    }

    #[test]
    fn ensure_l2g2_regions_along_loads_diagonal_corner_neighbors_for_stitching() {
        let dir = std::env::temp_dir().join(format!(
            "l2_geo_diag_corner_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::create_dir_all(&dir);

        let crc32 = |bytes: &[u8]| -> u32 {
            let mut crc = !0u32;
            for &b in bytes {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    crc = if (crc & 1) != 0 {
                        (crc >> 1) ^ 0xEDB8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        };
        let write_flat_l2g2 = |rx: u8, ry: u8| {
            let ox = ((i32::from(rx) - 20) * 32_768) as f32;
            let oy = ((i32::from(ry) - 18) * 32_768) as f32;
            let tris = [
                [[ox, oy, 0.0f32], [ox + 32_768.0, oy, 0.0], [ox + 32_768.0, oy + 32_768.0, 0.0]],
                [[ox, oy, 0.0f32], [ox + 32_768.0, oy + 32_768.0, 0.0], [ox, oy + 32_768.0, 0.0]],
            ];
            let min_b = [ox, oy, 0.0f32];
            let max_b = [ox + 32_768.0, oy + 32_768.0, 0.0f32];
            let mut bvh = Vec::new();
            bvh.extend_from_slice(&6u32.to_le_bytes());
            bvh.extend_from_slice(&2u32.to_le_bytes());
            bvh.extend_from_slice(&1u32.to_le_bytes());
            bvh.extend_from_slice(&(0x02u32 | 0x04u32).to_le_bytes());
            for c in min_b {
                bvh.extend_from_slice(&c.to_le_bytes());
            }
            for c in max_b {
                bvh.extend_from_slice(&c.to_le_bytes());
            }
            bvh.extend_from_slice(&0.0f32.to_le_bytes());
            bvh.extend_from_slice(&0u32.to_le_bytes());
            for tri in tris {
                for p in tri {
                    for c in p {
                        bvh.extend_from_slice(&c.to_le_bytes());
                    }
                }
            }
            for i in 0..6u32 {
                bvh.extend_from_slice(&i.to_le_bytes());
            }
            for c in min_b {
                bvh.extend_from_slice(&c.to_le_bytes());
            }
            for c in max_b {
                bvh.extend_from_slice(&c.to_le_bytes());
            }
            bvh.extend_from_slice(&0u32.to_le_bytes());
            bvh.extend_from_slice(&2u32.to_le_bytes());

            let mut nm = Vec::new();
            nm.extend_from_slice(b"RNM1");
            nm.extend_from_slice(&[1, rx, ry, 16, 4, 0]);
            nm.extend_from_slice(&20u16.to_le_bytes());
            nm.extend_from_slice(&46u16.to_le_bytes());
            nm.extend_from_slice(&1u16.to_le_bytes());
            nm.extend_from_slice(&4u32.to_le_bytes());
            nm.extend_from_slice(&1u32.to_le_bytes());
            nm.extend_from_slice(&4u32.to_le_bytes());
            nm.extend_from_slice(&0u32.to_le_bytes());
            nm.extend_from_slice(&1u32.to_le_bytes());
            nm.extend_from_slice(&1u32.to_le_bytes());
            nm.extend_from_slice(&1u32.to_le_bytes());
            nm.extend_from_slice(&0u32.to_le_bytes());
            nm.extend_from_slice(&1u32.to_le_bytes());
            for (vx, vy) in [(0u16, 0u16), (2048, 0), (2048, 2048), (0, 2048)] {
                nm.extend_from_slice(&vx.to_le_bytes());
                nm.extend_from_slice(&vy.to_le_bytes());
                nm.extend_from_slice(&0i16.to_le_bytes());
            }
            nm.extend_from_slice(&0u32.to_le_bytes());
            nm.extend_from_slice(&4u32.to_le_bytes());
            for i in 0..4u32 {
                nm.extend_from_slice(&i.to_le_bytes());
            }
            for _ in 0..4 {
                nm.extend_from_slice(&u32::MAX.to_le_bytes());
            }
            nm.extend_from_slice(&[0u8, 0, 0, 0]);
            nm.extend_from_slice(&0u32.to_le_bytes());
            nm.extend_from_slice(&1u32.to_le_bytes());
            nm.extend_from_slice(&0u32.to_le_bytes());

            let sections = [(0x0002u16, 1u16, bvh), (0x0003u16, 1u16, nm)];
            let dir_end = 64 + sections.len() * 24;
            let mut cursor = dir_end;
            let mut entries = Vec::new();
            for (kind, flags, payload) in &sections {
                let off = (cursor + 7) & !7;
                entries.push((*kind, *flags, crc32(payload), off as u64, payload.len() as u32));
                cursor = off + payload.len();
            }
            let mut out = vec![0u8; cursor];
            for (e, (_, _, payload)) in entries.iter().zip(sections.iter()) {
                let s = e.3 as usize;
                out[s..s + payload.len()].copy_from_slice(payload);
            }
            let payload_crc = crc32(&out[dir_end..]);
            for (i, e) in entries.iter().enumerate() {
                let p = 64 + i * 24;
                out[p..p + 2].copy_from_slice(&e.0.to_le_bytes());
                out[p + 2..p + 4].copy_from_slice(&e.1.to_le_bytes());
                out[p + 4..p + 8].copy_from_slice(&e.2.to_le_bytes());
                out[p + 8..p + 16].copy_from_slice(&e.3.to_le_bytes());
                out[p + 16..p + 20].copy_from_slice(&e.4.to_le_bytes());
                out[p + 20..p + 24].copy_from_slice(&e.4.to_le_bytes());
            }
            out[0..4].copy_from_slice(b"L2G2");
            out[4..6].copy_from_slice(&1u16.to_le_bytes());
            out[6..8].copy_from_slice(&0u16.to_le_bytes());
            out[10] = rx;
            out[11] = ry;
            out[14] = 16;
            out[15] = 4;
            out[16..18].copy_from_slice(&4500u16.to_le_bytes());
            out[18..20].copy_from_slice(&46u16.to_le_bytes());
            out[20..22].copy_from_slice(&(entries.len() as u16).to_le_bytes());
            out[28..32].copy_from_slice(&payload_crc.to_le_bytes());
            let total_len = out.len() as u64;
            out[32..40].copy_from_slice(&total_len.to_le_bytes());
            let wx = (i32::from(rx) - 20) * 32_768;
            let wy = (i32::from(ry) - 18) * 32_768;
            out[40..44].copy_from_slice(&wx.to_le_bytes());
            out[44..48].copy_from_slice(&wy.to_le_bytes());
            out[48..52].copy_from_slice(&0i32.to_le_bytes());
            out[52..56].copy_from_slice(&1u32.to_le_bytes());
            let hcrc = crc32(&out[0..64]);
            out[24..28].copy_from_slice(&hcrc.to_le_bytes());
            fs::write(dir.join(format!("{rx}_{ry}.l2g2")), out).unwrap();
        };

        write_flat_l2g2(20, 18);
        write_flat_l2g2(21, 18);
        write_flat_l2g2(21, 19);

        let mut geo = NativeGeodata::new_with_format(dir.clone(), GeodataFormat::L2g2);
        // Seal the exact diagonal corner (32768, 32768) with an east-west door leaf
        // perpendicular to the diagonal walk so cardinal corner neighbor (21, 18) must stitch.
        geo.hydrate_garden_of_eva_barriers(
            vec![[32_700.0, 32_764.0, -200.0, 32_836.0, 32_772.0, 200.0]],
            true,
        );
        let crossed = collect_crossed_regions(16_384.0, 16_384.0, 49_152.0, 49_152.0);
        assert_eq!(crossed.len(), 2, "sanity: exact corner diagonal yields only 2 entries");

        let path = geo
            .find_path((16_384, 16_384, 26), (49_152, 49_152, 26))
            .expect("diagonal corner path must lazy-load (21,18) and stitch");
        assert_eq!(path.first().copied(), Some((16_384, 16_384, 26)));
        assert_eq!(path.last().copied(), Some((49_152, 49_152, 26)));
        assert!(geo.l2g2_loaded.contains(&(21, 18)), "cardinal corner neighbor 21_18 must load");
        assert!(
            path.iter().any(|p| p.0 >= 32_768 && p.1 < 32_768),
            "expected stitched detour through (21, 18), got {path:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hybrid_l2g2_l2j_seam_both_directions_synthetic() {
        let dir = std::env::temp_dir().join(format!(
            "l2_geo_hybrid_seam_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::create_dir_all(&dir);

        // Region (20, 18) (`x=0..32768, y=0..32768`) as `.l2g2` (`raw_z=0` -> `server_z=26`),
        // with a small ceiling roof patch at (256..512, 256..512, raw_z=200) and a wall at (32000, 16000..16300).
        let mut tris = Vec::new();
        // Flat floor covering whole region (20, 18) so the eastern seam (x=32768) is open.
        tris.push([[0.0f32, 0.0, 0.0], [32_768.0, 0.0, 0.0], [32_768.0, 32_768.0, 0.0]]);
        tris.push([[0.0f32, 0.0, 0.0], [32_768.0, 32_768.0, 0.0], [0.0, 32_768.0, 0.0]]);
        // Overhead roof at (256..512, 256..512, raw_z=200 -> server_z=226).
        tris.push([[256.0f32, 256.0, 200.0], [512.0, 256.0, 200.0], [512.0, 512.0, 200.0]]);
        tris.push([[256.0f32, 256.0, 200.0], [512.0, 512.0, 200.0], [256.0, 512.0, 200.0]]);
        // Static wall on `.l2g2` side near seam at x=32500, y=2000..2300, z=-50..250.
        tris.push([[32_500.0f32, 2_000.0, -50.0], [32_500.0, 2_300.0, -50.0], [32_500.0, 2_300.0, 250.0]]);
        tris.push([[32_500.0f32, 2_000.0, -50.0], [32_500.0, 2_300.0, 250.0], [32_500.0, 2_000.0, 250.0]]);
        let quads = [(0u16, 0u16, 2048u16, 2048u16, 0i16, 0u8)];
        let reg_l2g2 = super::super::siege::tests::build_synthetic_server_l2g2(20, 18, &tris, &quads, 0);

        // Region (21, 18) (`x=32768..65536, y=0..32768`) as `.l2j` (`server_z=26`),
        // with a closed wall block (`nswe=0`) at x=33024..33152, y=1024..1152 and
        // a 2-layer ceiling block at (34000, 1000) (`z=26` + `z=226`).
        let mut l2j_index = vec![0i32; BLOCKS];
        let fz = 26i16.to_le_bytes();
        let wz = 26i16.to_le_bytes();
        let mut l2j_bytes = vec![0u8, fz[0], fz[1]];
        // Complex wall block at index 3 (`nswe=0`).
        let wall_off = l2j_bytes.len() as i32;
        l2j_bytes.push(1u8);
        let wall_cell = ((((26i16) / 8) as u16) << 4) | 0x00;
        for _ in 0..64 {
            l2j_bytes.push((wall_cell & 0xff) as u8);
            l2j_bytes.push((wall_cell >> 8) as u8);
        }
        let _ = wz;
        let wall_bx = (33_024 - 32_768) >> 7;
        let wall_by = 1_024 >> 7;
        l2j_index[((wall_bx as usize) << 8) + (wall_by as usize)] = wall_off;
        // Multi-layer ceiling block at (34000, 1000): floor=26, ceiling=226.
        let ceil_off = l2j_bytes.len() as i32;
        l2j_bytes.push(2u8);
        for _ in 0..64 {
            l2j_bytes.push(2u8);
            l2j_bytes.extend_from_slice(&((((26i16 / 8) as u16) << 4) | 0x0f).to_le_bytes());
            l2j_bytes.extend_from_slice(&((((226i16 / 8) as u16) << 4) | 0x0f).to_le_bytes());
        }
        let ceil_bx = (34_000 - 32_768) >> 7;
        let ceil_by = 1_000 >> 7;
        l2j_index[((ceil_bx as usize) << 8) + (ceil_by as usize)] = ceil_off;

        let mut geo = NativeGeodata::new_with_format(dir.clone(), GeodataFormat::L2g2);
        geo.register_test_l2g2_region(20, 18, reg_l2g2);
        geo.register_test_region(21, 18, l2j_index, l2j_bytes).unwrap();

        // 1. Per-region presence + exact Z continuity (0u jump, no +-26u drift).
        assert!(geo.has_region_for(32_600, 5_000));
        assert!(geo.has_region_for(32_900, 5_000));
        assert_eq!(geo.floor_z(32_600, 5_000, 26), Some(26));
        assert_eq!(geo.floor_z(32_900, 5_000, 26), Some(26));

        // 2. Ceiling check uses `.l2g2` on (20,18) and `.l2j` on (21,18).
        assert_eq!(geo.has_ceiling_within(320, 320, 26, 300), Some(true));
        assert_eq!(geo.has_ceiling_within(34_000, 1_000, 26, 300), Some(true));
        assert_eq!(geo.has_ceiling_within(32_900, 5_000, 26, 300), Some(false));

        // 3. Open seam straight walk + LOS BOTH directions.
        assert_eq!(
            geo.walk_straight_end((32_400, 5_000, 26), (33_100, 5_000, 26)),
            (true, (33_100, 5_000, 26))
        );
        assert_eq!(
            geo.walk_straight_end((33_100, 5_000, 26), (32_400, 5_000, 26)),
            (true, (32_400, 5_000, 26))
        );
        assert!(geo.has_line_of_sight((32_400, 5_000, 26), (33_100, 5_000, 26)));
        assert!(geo.has_line_of_sight((33_100, 5_000, 26), (32_400, 5_000, 26)));

        // 4. `.l2j` closed wall blocks `.l2g2 -> .l2j` walk (and reverse); `.l2g2` wall blocks `.l2j -> .l2g2` LOS/walk.
        assert!(!geo.walk_straight_end((32_400, 1_080, 26), (33_200, 1_080, 26)).0);
        assert!(!geo.walk_straight_end((33_200, 1_080, 26), (32_400, 1_080, 26)).0);
        assert!(!geo.walk_straight_end((33_000, 2_150, 26), (32_200, 2_150, 26)).0);
        assert!(!geo.has_line_of_sight((33_000, 2_150, 26), (32_200, 2_150, 26)));

        // 5. Hybrid find_path crosses BOTH directions cleanly, including detour around `.l2j` wall.
        let p_fwd = geo
            .find_path((32_400, 5_000, 26), (33_200, 5_000, 26))
            .expect("l2g2 -> l2j open seam path");
        assert_eq!(p_fwd.first().copied(), Some((32_400, 5_000, 26)));
        assert_eq!(p_fwd.last().copied(), Some((33_200, 5_000, 26)));
        let p_rev = geo
            .find_path((33_200, 5_000, 26), (32_400, 5_000, 26))
            .expect("l2j -> l2g2 open seam path");
        assert_eq!(p_rev.first().copied(), Some((33_200, 5_000, 26)));
        assert_eq!(p_rev.last().copied(), Some((32_400, 5_000, 26)));
        let p_detour = geo
            .find_path((32_400, 1_080, 26), (33_400, 1_080, 26))
            .expect("hybrid path must detour around .l2j wall");
        assert_eq!(p_detour.first().copied(), Some((32_400, 1_080, 26)));
        let detour_end = *p_detour.last().unwrap();
        let detour_dist = ((detour_end.0 - 33_400) as f64).hypot((detour_end.1 - 1_080) as f64);
        assert!(detour_dist <= 48.5 && detour_end.2 == 26, "expected detour end within goal_radius=48 of (33400,1080,26), got {detour_end:?}");
        assert!(
            p_detour.iter().any(|p| p.1 < 1_024 || p.1 > 1_152),
            "detour must route around .l2j wall block y=1024..1152, got {p_detour:?}"
        );

        // 6. Floating / swim crossing BOTH directions with surface clamp and `.l2j` wall block.
        assert_eq!(
            geo.walk_straight_floating_end((32_400, 5_000, 80), (33_100, 5_000, 120), Some(100.0)),
            (true, (33_100, 5_000, 100))
        );
        assert_eq!(
            geo.walk_straight_floating_end((33_100, 5_000, 120), (32_400, 5_000, 80), Some(100.0)),
            (true, (32_400, 5_000, 80))
        );
        assert!(
            !geo.walk_straight_floating_end((32_400, 1_080, 26), (33_200, 1_080, 26), Some(100.0)).0
        );

        // 7. Dismount falls back to `.l2j` on (21, 18) (allows open floor, denies closed block).
        assert_eq!(
            geo.safe_dismount_landing(32_900, 5_000, 120),
            DismountOutcome::Allow {
                z: 26.0,
                tag: SurfaceTag::Walkable,
            }
        );
        assert_eq!(
            geo.safe_dismount_landing(33_060, 1_060, 120),
            DismountOutcome::Deny
        );

        // 8. Missing-region drain ignores `.l2j`-backed fallback regions.
        geo.l2g2_missing.insert((21, 18));
        geo.missing.insert((22, 18));
        geo.l2g2_missing.insert((22, 18));
        let mut seen = HashSet::new();
        let drained = geo.drain_new_missing_regions(&mut seen);
        assert!(drained.contains(&(22, 18)), "region missing in BOTH backends must be reported: {drained:?}");
        assert!(!drained.contains(&(21, 18)), "fallback .l2j region must not be reported missing: {drained:?}");
        assert!(!drained.contains(&(20, 18)), "loaded .l2g2 region must not be reported missing: {drained:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hybrid_real_17_25_with_l2j_neighbors_seam_probe() {
        let (Ok(pilot_dir), Ok(l2j_dir)) = (
            std::env::var("L2G2_TEST_PILOT_DIR"),
            std::env::var("L2J_TEST_GEODATA_DIR"),
        ) else {
            return;
        };
        let pilot = PathBuf::from(pilot_dir).join("17_25.l2g2");
        if !pilot.is_file() {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "l2_geo_real_hybrid_17_25_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::create_dir_all(&dir);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&pilot, dir.join("17_25.l2g2")).unwrap();
            for name in [
                "16_24.l2j",
                "16_25.l2j",
                "16_26.l2j",
                "17_24.l2j",
                "17_26.l2j",
                "18_24.l2j",
                "18_25.l2j",
                "18_26.l2j",
            ] {
                let src = PathBuf::from(&l2j_dir).join(name);
                if src.is_file() {
                    std::os::unix::fs::symlink(src, dir.join(name)).unwrap();
                }
            }
        }
        let mut geo = NativeGeodata::new_with_format(dir.clone(), GeodataFormat::L2g2);
        // Probe all 4 borders of 17_25 (`x=[-98304..-65536], y=[229376..262144]`).
        let mut total_walk_ok = 0usize;
        let mut total_walk_tested = 0usize;
        for (label, samples) in [
            (
                "17_25.W<->16_25.E",
                (0..64)
                    .map(|i| {
                        let y = 229_400 + i * 512;
                        ((-98_272, y), (-98_336, y))
                    })
                    .collect::<Vec<_>>(),
            ),
            (
                "17_25.E<->18_25.W",
                (0..64)
                    .map(|i| {
                        let y = 229_400 + i * 512;
                        ((-65_568, y), (-65_504, y))
                    })
                    .collect::<Vec<_>>(),
            ),
            (
                "17_25.N<->17_24.S",
                (0..64)
                    .map(|i| {
                        let x = -98_272 + i * 512;
                        ((x, 229_408), (x, 229_344))
                    })
                    .collect::<Vec<_>>(),
            ),
            (
                "17_25.S<->17_26.N",
                (0..64)
                    .map(|i| {
                        let x = -98_272 + i * 512;
                        ((x, 262_112), (x, 262_176))
                    })
                    .collect::<Vec<_>>(),
            ),
        ] {
            let mut deltas = Vec::new();
            let mut fwd_ok = 0usize;
            let mut rev_ok = 0usize;
            let mut los_ok = 0usize;
            let mut fwd_fails = 0usize;
            let mut rev_fails = 0usize;
            for (p_in, p_out) in samples {
                let z_in = geo.floor_z(p_in.0, p_in.1, -3_750);
                let z_out = geo.floor_z(p_out.0, p_out.1, z_in.unwrap_or(-3_750));
                if let (Some(zi), Some(zo)) = (z_in, z_out) {
                    deltas.push((zi - zo).abs());
                    total_walk_tested += 1;
                    let (wf, sf) = geo.walk_straight_end((p_in.0, p_in.1, zi), (p_out.0, p_out.1, zo));
                    if wf {
                        fwd_ok += 1;
                        total_walk_ok += 1;
                    } else if fwd_fails < 3 {
                        fwd_fails += 1;
                        eprintln!("  FWD_FAIL {label} {p_in:?}@{zi} -> {p_out:?}@{zo} stop={sf:?}");
                    }
                    let (wr, sr) = geo.walk_straight_end((p_out.0, p_out.1, zo), (p_in.0, p_in.1, zi));
                    if wr {
                        rev_ok += 1;
                    } else if rev_fails < 3 {
                        rev_fails += 1;
                        eprintln!("  REV_FAIL {label} {p_out:?}@{zo} -> {p_in:?}@{zi} stop={sr:?}");
                    }
                    if geo.has_line_of_sight((p_in.0, p_in.1, zi), (p_out.0, p_out.1, zo)) {
                        los_ok += 1;
                    }
                } else if label.contains("16_25") && fwd_fails < 3 {
                    fwd_fails += 1;
                    eprintln!("  FLOOR_NONE {label} {p_in:?}->{z_in:?} {p_out:?}->{z_out:?}");
                }
            }
            deltas.sort_unstable();
            let n = deltas.len();
            let med = if n > 0 { deltas[n / 2] } else { -1 };
            let p95 = if n > 0 { deltas[(n * 95) / 100] } else { -1 };
            let max = deltas.last().copied().unwrap_or(-1);
            eprintln!(
                "HYBRID_SEAM {label}: n={n} dz_med={med} dz_p95={p95} dz_max={max} walk_fwd={fwd_ok}/{n} walk_rev={rev_ok}/{n} los={los_ok}/{n}"
            );
            assert!(n > 0, "{label} must return floor_z on both sides");
        }
        assert!(total_walk_tested > 0 && total_walk_ok > 0);
        // Verify 17_25.l2g2 ocean uses RWV1 (`-4754..-3754` server frame).
        assert!(geo.has_l2g2_water_volumes(-66_000, 240_000));
        assert!(geo.is_in_static_water(-66_000, 240_000, -3_760));
        assert!(!geo.is_in_static_water(-66_000, 240_000, -3_740));
        assert_eq!(geo.l2g2_water_surface_height(-66_000, 240_000, -3_760), Some(-3753.9931640625));
        // Check 17_25.S swimming surface (-3760) vs seabed border wall (`tri_index=275344`).
        let swim_s_fwd = geo.walk_straight_floating_end((-80_000, 262_112, -3_760), (-80_000, 262_176, -3_760), Some(-3_754.0));
        let swim_s_rev = geo.walk_straight_floating_end((-80_000, 262_176, -3_780), (-80_000, 262_112, -3_780), Some(-3_754.0));
        let swim_e_fwd = geo.walk_straight_floating_end((-65_568, 240_000, -3_760), (-65_504, 240_000, -3_760), Some(-3_754.0));
        let swim_e_rev = geo.walk_straight_floating_end((-65_504, 240_000, -3_780), (-65_568, 240_000, -3_780), Some(-3_754.0));
        let rc_s_surf = geo.l2g2.get_region(17, 25).unwrap().raycast_server([-80_000.0, 262_112.0, -3_760.0], [-80_000.0, 262_144.0, -3_760.0]);
        eprintln!("  SWIM_S fwd={swim_s_fwd:?} rev={swim_s_rev:?} rc_s_surf={rc_s_surf:?} | SWIM_E fwd={swim_e_fwd:?} rev={swim_e_rev:?}");
        assert!(swim_s_fwd.0 && swim_s_rev.0, "ocean surface swim across 17_25.S<->17_26.N must succeed both ways");
        assert!(swim_e_fwd.0 && swim_e_rev.0, "ocean surface swim across 17_25.E<->18_25.W must succeed both ways");
        // Verify live smoke regressions on 17_25.l2g2: east_ocean shoreline swim + magic_shop_to_harbor ramp.
        let eo_a = (-68_176, 255_436, -3_759);
        let eo_b = (-67_905, 255_460, -3_809);
        let eo_c = (-65_200, 255_436, -4_656);
        let eo_surf = (-65_800, 255_436, -3_765);
        let fl_ab = geo.walk_straight_floating_end(eo_a, eo_b, Some(-3_754.0));
        let fl_ac = geo.walk_straight_floating_end(eo_a, eo_c, Some(-3_754.0));
        let fl_as = geo.walk_straight_floating_end(eo_a, eo_surf, Some(-3_754.0));
        let ws_ab = geo.walk_straight_end(eo_a, eo_b);
        let ws_hr = geo.walk_straight_end((-89_313, 244_126, -3_466), (-89_540, 244_228, -3_450));
        assert!(fl_ab.0, "east_ocean wp72->73 swim must clear gently sloping seabed: {fl_ab:?}");
        assert!(fl_ac.0, "east_ocean shoreline->deep seabed swim must clear sloping seabed: {fl_ac:?}");
        assert!(fl_as.0, "east_ocean shoreline->ocean surface swim must succeed: {fl_as:?}");
        assert!(ws_ab.0, "east_ocean wp72->73 walk_straight must succeed: {ws_ab:?}");
        assert!(ws_hr.0, "magic_shop_to_harbor bowed ramp pid=5200 must walk cleanly: {ws_hr:?}");
        // Check 17_25.W land crossing using actual land hint_z from 16_25.
        let mut w_ok_fwd = 0usize;
        let mut w_ok_rev = 0usize;
        let mut w_n = 0usize;
        let mut w_deltas = Vec::new();
        for i in 0..64 {
            let y = 229_400 + i * 512;
            let z_out = geo.floor_z(-98_336, y, -2_000);
            let z_in = geo.floor_z(-98_272, y, z_out.unwrap_or(-2_000));
            if let (Some(zi), Some(zo)) = (z_in, z_out) {
                w_n += 1;
                w_deltas.push((zi - zo).abs());
                if geo.walk_straight_end((-98_272, y, zi), (-98_336, y, zo)).0 {
                    w_ok_fwd += 1;
                }
                if geo.walk_straight_end((-98_336, y, zo), (-98_272, y, zi)).0 {
                    w_ok_rev += 1;
                }
            }
        }
        w_deltas.sort_unstable();
        if !w_deltas.is_empty() {
            let wn = w_deltas.len();
            eprintln!("HYBRID_SEAM_W_HIGH_HINT: n={w_n} dz_med={} dz_p95={} dz_max={} walk_fwd={w_ok_fwd}/{w_n} walk_rev={w_ok_rev}/{w_n}", w_deltas[wn/2], w_deltas[(wn*95)/100], w_deltas[wn-1]);
        }
        // Neighbor regions are loaded as `.l2j` fallback, NOT `.l2g2`.
        assert!(geo.l2g2_loaded.contains(&(17, 25)));
        for nbr in [(16, 25), (17, 24), (18, 25), (17, 26)] {
            assert!(!geo.l2g2_loaded.contains(&nbr));
            assert!(geo.loaded.contains(&nbr));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hybrid_rwv1_to_l2j_clamp_stays_above_shallow_seabed() {
        let crc32 = |bytes: &[u8]| -> u32 {
            let mut crc = !0u32;
            for &b in bytes {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    crc = if (crc & 1) != 0 {
                        (crc >> 1) ^ 0xEDB8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        };
        let build_l2g2 = |tris: Vec<[[f32; 3]; 3]>| -> Arc<L2g2Region> {
            let mut rwv1 = Vec::new();
            rwv1.extend_from_slice(b"RWV1");
            rwv1.extend_from_slice(&[1u8, 20, 18, 0]);
            rwv1.extend_from_slice(&1u32.to_le_bytes());
            rwv1.extend_from_slice(&0u32.to_le_bytes());
            for v in [0.0f32, 0.0, -4_780.0, 32_768.0, 32_768.0, -3_780.0] {
                rwv1.extend_from_slice(&v.to_le_bytes());
            }
            rwv1.extend_from_slice(&[0u8, 0, 0, 0]);
            rwv1.extend_from_slice(&(-3_780.0f32).to_le_bytes());
            rwv1.extend_from_slice(&0.0f32.to_le_bytes());
            rwv1.extend_from_slice(&0.0f32.to_le_bytes());
            rwv1.extend_from_slice(&4u32.to_le_bytes());
            for [px, py] in [
                [0.0f32, 0.0],
                [32_768.0, 0.0],
                [32_768.0, 32_768.0],
                [0.0, 32_768.0],
            ] {
                rwv1.extend_from_slice(&px.to_le_bytes());
                rwv1.extend_from_slice(&py.to_le_bytes());
            }
            let mut min_z = f32::INFINITY;
            let mut max_z = f32::NEG_INFINITY;
            for tri in &tris {
                for p in tri {
                    min_z = min_z.min(p[2]);
                    max_z = max_z.max(p[2]);
                }
            }
            let nverts = (tris.len() * 3) as u32;
            let ntris = tris.len() as u32;
            let mut bvh = Vec::new();
            bvh.extend_from_slice(&nverts.to_le_bytes());
            bvh.extend_from_slice(&ntris.to_le_bytes());
            bvh.extend_from_slice(&1u32.to_le_bytes());
            bvh.extend_from_slice(&(0x02u32 | 0x04u32).to_le_bytes());
            for v in [0.0f32, 0.0, min_z, 32_768.0, 32_768.0, max_z] {
                bvh.extend_from_slice(&v.to_le_bytes());
            }
            bvh.extend_from_slice(&0.0f32.to_le_bytes());
            bvh.extend_from_slice(&0u32.to_le_bytes());
            for tri in &tris {
                for p in tri {
                    for c in p {
                        bvh.extend_from_slice(&c.to_le_bytes());
                    }
                }
            }
            for i in 0..nverts {
                bvh.extend_from_slice(&i.to_le_bytes());
            }
            for v in [0.0f32, 0.0, min_z, 32_768.0, 32_768.0, max_z] {
                bvh.extend_from_slice(&v.to_le_bytes());
            }
            bvh.extend_from_slice(&0u32.to_le_bytes());
            bvh.extend_from_slice(&ntris.to_le_bytes());
            let sections = [(0x0002u16, 1u16, bvh), (0x0004u16, 0u16, rwv1)];
            let dir_end = 64 + sections.len() * 24;
            let mut cursor = dir_end;
            let mut entries = Vec::new();
            for (kind, flags, payload) in &sections {
                let off = (cursor + 7) & !7;
                entries.push((*kind, *flags, crc32(payload), off as u64, payload.len() as u32));
                cursor = off + payload.len();
            }
            let mut reg_bytes = vec![0u8; cursor];
            for (e, (_, _, payload)) in entries.iter().zip(sections.iter()) {
                let s = e.3 as usize;
                reg_bytes[s..s + payload.len()].copy_from_slice(payload);
            }
            let payload_crc = crc32(&reg_bytes[dir_end..]);
            for (i, e) in entries.iter().enumerate() {
                let p = 64 + i * 24;
                reg_bytes[p..p + 2].copy_from_slice(&e.0.to_le_bytes());
                reg_bytes[p + 2..p + 4].copy_from_slice(&e.1.to_le_bytes());
                reg_bytes[p + 4..p + 8].copy_from_slice(&e.2.to_le_bytes());
                reg_bytes[p + 8..p + 16].copy_from_slice(&e.3.to_le_bytes());
                reg_bytes[p + 16..p + 20].copy_from_slice(&e.4.to_le_bytes());
                reg_bytes[p + 20..p + 24].copy_from_slice(&e.4.to_le_bytes());
            }
            reg_bytes[0..4].copy_from_slice(b"L2G2");
            reg_bytes[4..6].copy_from_slice(&1u16.to_le_bytes());
            reg_bytes[10] = 20;
            reg_bytes[11] = 18;
            reg_bytes[14] = 16;
            reg_bytes[15] = 4;
            reg_bytes[16..18].copy_from_slice(&4500u16.to_le_bytes());
            reg_bytes[18..20].copy_from_slice(&46u16.to_le_bytes());
            reg_bytes[20..22].copy_from_slice(&(entries.len() as u16).to_le_bytes());
            reg_bytes[28..32].copy_from_slice(&payload_crc.to_le_bytes());
            let total_len = reg_bytes.len() as u64;
            reg_bytes[32..40].copy_from_slice(&total_len.to_le_bytes());
            reg_bytes[48..52].copy_from_slice(&(min_z as i32).to_le_bytes());
            reg_bytes[52..56].copy_from_slice(&1u32.to_le_bytes());
            let hcrc = crc32(&reg_bytes[0..64]);
            reg_bytes[24..28].copy_from_slice(&hcrc.to_le_bytes());
            Arc::new(L2g2Region::from_bytes(&reg_bytes).expect("decode shallow rwv1 l2g2"))
        };

        // Shallow seabed at raw `-3796` -> server `-3770` (10u ABOVE `.l2j` surface `-3780`).
        // RWV1 surface is raw `-3780` -> server `-3754`.
        let shallow_tris = vec![
            [[0.0f32, 0.0, -3_796.0], [32_768.0, 0.0, -3_796.0], [32_768.0, 32_768.0, -3_796.0]],
            [[0.0f32, 0.0, -3_796.0], [32_768.0, 32_768.0, -3_796.0], [0.0, 32_768.0, -3_796.0]],
        ];
        let mut geo = NativeGeodata::new_with_format(PathBuf::new(), GeodataFormat::L2g2);
        geo.register_test_l2g2_region(20, 18, build_l2g2(shallow_tris.clone()));
        let zb = (-4_656i16).to_le_bytes();
        geo.register_test_region(21, 18, vec![0i32; 65_536], vec![0u8, zb[0], zb[1]])
            .unwrap();

        // Crossing from shallow RWV1 shelf at z=-3760 into deep .l2j ocean with surface_height=-3780
        // must NOT clamp fz below the -3770 seabed and must succeed.
        let (ok, end) = geo.walk_straight_floating_end(
            (32_500, 500, -3_760),
            (33_100, 500, -3_765),
            Some(-3_780.0),
        );
        assert!(ok, "shallow RWV1 -> .l2j crossing must not fail under seabed: {end:?}");
        assert_eq!(end, (33_100, 500, -3_780));

        // Negative control: adding a vertical wall at x=32650 inside the RWV1 shelf still blocks.
        let mut wall_tris = shallow_tris;
        wall_tris.push([[32_650.0, 0.0, -3_900.0], [32_650.0, 1_000.0, -3_900.0], [32_650.0, 1_000.0, -3_600.0]]);
        wall_tris.push([[32_650.0, 0.0, -3_900.0], [32_650.0, 1_000.0, -3_600.0], [32_650.0, 0.0, -3_600.0]]);
        geo.register_test_l2g2_region(20, 18, build_l2g2(wall_tris));
        let (wall_ok, wall_stop) = geo.walk_straight_floating_end(
            (32_500, 500, -3_760),
            (33_100, 500, -3_765),
            Some(-3_780.0),
        );
        assert!(!wall_ok, "vertical wall on shallow shelf must still block");
        assert!(wall_stop.0 >= 32_500 && wall_stop.0 < 32_650, "unexpected wall stop: {wall_stop:?}");
    }

    #[test]
    fn hybrid_los_eye_offsets_and_seam_wall_guard() {
        let crc32 = |bytes: &[u8]| -> u32 {
            let mut crc = !0u32;
            for &b in bytes {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    crc = if (crc & 1) != 0 {
                        (crc >> 1) ^ 0xEDB8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        };
        let build_l2g2 = |tris: Vec<[[f32; 3]; 3]>| -> Arc<L2g2Region> {
            let mut min_z = f32::INFINITY;
            let mut max_z = f32::NEG_INFINITY;
            for tri in &tris {
                for p in tri {
                    min_z = min_z.min(p[2]);
                    max_z = max_z.max(p[2]);
                }
            }
            let nverts = (tris.len() * 3) as u32;
            let ntris = tris.len() as u32;
            let mut bvh = Vec::new();
            bvh.extend_from_slice(&nverts.to_le_bytes());
            bvh.extend_from_slice(&ntris.to_le_bytes());
            bvh.extend_from_slice(&1u32.to_le_bytes());
            bvh.extend_from_slice(&(0x02u32 | 0x04u32).to_le_bytes());
            for v in [0.0f32, 0.0, min_z, 32_768.0, 32_768.0, max_z] {
                bvh.extend_from_slice(&v.to_le_bytes());
            }
            bvh.extend_from_slice(&0.0f32.to_le_bytes());
            bvh.extend_from_slice(&0u32.to_le_bytes());
            for tri in &tris {
                for p in tri {
                    for c in p {
                        bvh.extend_from_slice(&c.to_le_bytes());
                    }
                }
            }
            for i in 0..nverts {
                bvh.extend_from_slice(&i.to_le_bytes());
            }
            for v in [0.0f32, 0.0, min_z, 32_768.0, 32_768.0, max_z] {
                bvh.extend_from_slice(&v.to_le_bytes());
            }
            bvh.extend_from_slice(&0u32.to_le_bytes());
            bvh.extend_from_slice(&ntris.to_le_bytes());
            let sections = [(0x0002u16, 1u16, bvh)];
            let dir_end = 64 + sections.len() * 24;
            let mut reg_bytes = vec![0u8; dir_end + sections[0].2.len()];
            reg_bytes[dir_end..].copy_from_slice(&sections[0].2);
            let payload_crc = crc32(&reg_bytes[dir_end..]);
            reg_bytes[64..66].copy_from_slice(&0x0002u16.to_le_bytes());
            reg_bytes[66..68].copy_from_slice(&1u16.to_le_bytes());
            reg_bytes[68..72].copy_from_slice(&crc32(&sections[0].2).to_le_bytes());
            reg_bytes[72..80].copy_from_slice(&(dir_end as u64).to_le_bytes());
            reg_bytes[80..84].copy_from_slice(&(sections[0].2.len() as u32).to_le_bytes());
            reg_bytes[84..88].copy_from_slice(&(sections[0].2.len() as u32).to_le_bytes());
            reg_bytes[0..4].copy_from_slice(b"L2G2");
            reg_bytes[4..6].copy_from_slice(&1u16.to_le_bytes());
            reg_bytes[10] = 20;
            reg_bytes[11] = 18;
            reg_bytes[14] = 16;
            reg_bytes[15] = 4;
            reg_bytes[16..18].copy_from_slice(&4500u16.to_le_bytes());
            reg_bytes[18..20].copy_from_slice(&46u16.to_le_bytes());
            reg_bytes[20..22].copy_from_slice(&1u16.to_le_bytes());
            reg_bytes[28..32].copy_from_slice(&payload_crc.to_le_bytes());
            let total_len = reg_bytes.len() as u64;
            reg_bytes[32..40].copy_from_slice(&total_len.to_le_bytes());
            reg_bytes[48..52].copy_from_slice(&(min_z as i32).to_le_bytes());
            reg_bytes[52..56].copy_from_slice(&1u32.to_le_bytes());
            let hcrc = crc32(&reg_bytes[0..64]);
            reg_bytes[24..28].copy_from_slice(&hcrc.to_le_bytes());
            Arc::new(L2g2Region::from_bytes(&reg_bytes).expect("decode seam l2g2"))
        };

        // Flat ground at raw 0 + thin wall right on x=32768 (seam border) height 40 raw.
        let tris = vec![
            [[0.0f32, 0.0, 0.0], [32_768.0, 0.0, 0.0], [32_768.0, 32_768.0, 0.0]],
            [[0.0f32, 0.0, 0.0], [32_768.0, 32_768.0, 0.0], [0.0, 32_768.0, 0.0]],
            [[32_768.0, 0.0, 0.0], [32_768.0, 1_000.0, 0.0], [32_768.0, 1_000.0, 40.0]],
            [[32_768.0, 0.0, 0.0], [32_768.0, 1_000.0, 40.0], [32_768.0, 0.0, 40.0]],
        ];
        let mut geo = NativeGeodata::new_with_format(PathBuf::new(), GeodataFormat::L2g2);
        geo.register_test_l2g2_region(20, 18, build_l2g2(tris));
        let zb = (26i16).to_le_bytes();
        geo.register_test_region(21, 18, vec![0i32; 65_536], vec![0u8, zb[0], zb[1]])
            .unwrap();

        assert!(!geo.has_line_of_sight_with_eye_offsets(
            (32_600, 500, 26),
            (32_900, 500, 26),
            los_eye_offset_for_size(18.0),
            los_eye_offset_for_size(18.0),
        ));
        assert!(geo.has_line_of_sight_with_eye_offsets(
            (32_600, 500, 26),
            (32_900, 500, 26),
            los_eye_offset_for_size(28.0),
            los_eye_offset_for_size(28.0),
        ));
    }

    #[test]
    fn lazy_l2j_load_stamps_water_zone_static_fields() {
        let dir = std::env::temp_dir().join(format!(
            "l2_geodata_lazy_stamp_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let zb = (-4_656i16).to_le_bytes();
        let mut l2j = vec![0u8; 65_536 * 3];
        for i in 0..65_536 {
            l2j[i * 3 + 1] = zb[0];
            l2j[i * 3 + 2] = zb[1];
        }
        fs::write(dir.join("20_18.l2j"), &l2j).unwrap();
        let mut geo = NativeGeodata::new_with_format(dir.clone(), GeodataFormat::L2j);
        let zone = l2_world_data::zones::WaterZone {
            id: 999_001,
            shape: l2_world_data::zones::WaterZoneShape::NPoly,
            min_x: 0,
            max_x: 32_768,
            min_y: 0,
            max_y: 32_768,
            min_z: -4_780,
            max_z: -3_780,
        };
        assert_eq!(geo.stamp_water_zone_static_fields(&[zone]), 0);
        assert_eq!(geo.floor_z(500, 500, -4_000), Some(-4_656));
        assert!(geo.is_in_static_water(500, 500, -4_000));
        assert!(!geo.is_in_static_water(500, 500, -3_700));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn l2g2_mode_does_not_load_l2j_when_l2g2_region_exists() {
        let dir = std::env::temp_dir().join(format!(
            "l2_geodata_no_l2j_pollute_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let zb = (-4_656i16).to_le_bytes();
        let mut l2j = vec![0u8; 65_536 * 3];
        for i in 0..65_536 {
            l2j[i * 3 + 1] = zb[0];
            l2j[i * 3 + 2] = zb[1];
        }
        fs::write(dir.join("20_18.l2j"), &l2j).unwrap();
        let mut geo = NativeGeodata::new_with_format(dir.clone(), GeodataFormat::L2g2);
        geo.l2g2_loaded.insert((20, 18));
        assert!(!geo.ensure_l2j_fallback_only(20, 18));
        assert!(!geo.loaded.contains(&(20, 18)));
        assert!(!geo.world.has_loaded_region(500, 500));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hybrid_slide_move_wyvern_handles_l2j_crossing_l2g2_wall_and_missing_region() {
        let crc32 = |bytes: &[u8]| -> u32 {
            let mut crc = !0u32;
            for &b in bytes {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    crc = if (crc & 1) != 0 {
                        (crc >> 1) ^ 0xEDB8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        };
        // Build region (17, 25) [`x=-98304..-65537`, `y=229376..262143`] as `.l2g2`
        // with a vertical wall at x=-98200, y in [240000..241000], raw z in [-4000..-3000].
        let tris = [
            [[-98_200.0f32, 240_000.0, -4_000.0], [-98_200.0, 241_000.0, -4_000.0], [-98_200.0, 241_000.0, -3_000.0]],
            [[-98_200.0f32, 240_000.0, -4_000.0], [-98_200.0, 241_000.0, -3_000.0], [-98_200.0, 240_000.0, -3_000.0]],
        ];
        let min_b = [-98_200.0f32, 240_000.0, -4_000.0];
        let max_b = [-98_200.0f32, 241_000.0, -3_000.0];
        let mut bvh = Vec::new();
        bvh.extend_from_slice(&6u32.to_le_bytes());
        bvh.extend_from_slice(&2u32.to_le_bytes());
        bvh.extend_from_slice(&1u32.to_le_bytes());
        bvh.extend_from_slice(&(0x02u32 | 0x04u32).to_le_bytes());
        for c in min_b {
            bvh.extend_from_slice(&c.to_le_bytes());
        }
        for c in max_b {
            bvh.extend_from_slice(&c.to_le_bytes());
        }
        bvh.extend_from_slice(&0.0f32.to_le_bytes());
        bvh.extend_from_slice(&0u32.to_le_bytes());
        for tri in &tris {
            for p in tri {
                for c in p {
                    bvh.extend_from_slice(&c.to_le_bytes());
                }
            }
        }
        for i in 0..6u32 {
            bvh.extend_from_slice(&i.to_le_bytes());
        }
        for c in min_b {
            bvh.extend_from_slice(&c.to_le_bytes());
        }
        for c in max_b {
            bvh.extend_from_slice(&c.to_le_bytes());
        }
        bvh.extend_from_slice(&0u32.to_le_bytes());
        bvh.extend_from_slice(&2u32.to_le_bytes());
        let dir_end = 64 + 24;
        let off = (dir_end + 7) & !7;
        let mut reg_bytes = vec![0u8; off + bvh.len()];
        reg_bytes[off..off + bvh.len()].copy_from_slice(&bvh);
        let payload_crc = crc32(&reg_bytes[dir_end..]);
        reg_bytes[64..66].copy_from_slice(&0x0002u16.to_le_bytes());
        reg_bytes[66..68].copy_from_slice(&1u16.to_le_bytes());
        reg_bytes[68..72].copy_from_slice(&crc32(&bvh).to_le_bytes());
        reg_bytes[72..80].copy_from_slice(&(off as u64).to_le_bytes());
        reg_bytes[80..84].copy_from_slice(&(bvh.len() as u32).to_le_bytes());
        reg_bytes[84..88].copy_from_slice(&(bvh.len() as u32).to_le_bytes());
        reg_bytes[0..4].copy_from_slice(b"L2G2");
        reg_bytes[4..6].copy_from_slice(&1u16.to_le_bytes());
        reg_bytes[10] = 17;
        reg_bytes[11] = 25;
        reg_bytes[14] = 16;
        reg_bytes[15] = 2;
        reg_bytes[16..18].copy_from_slice(&4500u16.to_le_bytes());
        reg_bytes[18..20].copy_from_slice(&46u16.to_le_bytes());
        reg_bytes[20..22].copy_from_slice(&1u16.to_le_bytes());
        reg_bytes[28..32].copy_from_slice(&payload_crc.to_le_bytes());
        let total_len = reg_bytes.len() as u64;
        reg_bytes[32..40].copy_from_slice(&total_len.to_le_bytes());
        reg_bytes[40..44].copy_from_slice(&(-98_304i32).to_le_bytes());
        reg_bytes[44..48].copy_from_slice(&229_376i32.to_le_bytes());
        reg_bytes[48..52].copy_from_slice(&(-4_000i32).to_le_bytes());
        reg_bytes[52..56].copy_from_slice(&1u32.to_le_bytes());
        let hcrc = crc32(&reg_bytes[0..64]);
        reg_bytes[24..28].copy_from_slice(&hcrc.to_le_bytes());

        let mut geo = NativeGeodata::new_with_format(PathBuf::new(), GeodataFormat::L2g2);
        let reg = Arc::new(L2g2Region::from_bytes(&reg_bytes).expect("decode synthetic 17_25"));
        geo.register_test_l2g2_region(17, 25, reg);

        // Loaded `.l2j` neighbor (16, 25) [`x=-131072..-98305`, `y=229376..262143`], flat seabed -4656,
        // stamped static water [-4780, -3780] covering x in [-100000..-99000], y in [240000..241000].
        let zb = (-4_656i16).to_le_bytes();
        geo.register_test_region(16, 25, vec![0i32; 65_536], vec![0u8, zb[0], zb[1]])
            .unwrap();
        let _ = geo.stamp_water_zone_static_fields(&[l2_world_data::zones::WaterZone {
            id: 42,
            shape: l2_world_data::zones::WaterZoneShape::Cuboid,
            min_x: -100_000,
            max_x: -99_000,
            min_y: 240_000,
            max_y: 241_000,
            min_z: -4_780,
            max_z: -3_780,
        }]);
        let r = l2_geodata_core::WYVERN_CAPSULE_RADIUS_U;

        // (a) Flight inside loaded `.l2j` (16, 25) succeeds in open sky (no MissingRegion freeze!).
        let l2j_open = geo
            .slide_move_wyvern((-98_500, 240_500, -3_400), (-98_800, 240_500, -3_400), r)
            .expect("L2g2 mode returns Some");
        assert_eq!(l2j_open.denied_reason, None);
        assert!(!l2j_open.blocked);
        assert_eq!(l2j_open.end, [-98_800.0, 240_500.0, -3_400.0]);

        // (b1) Open-air crossing 17_25.l2g2 -> 16_25.l2j succeeds and next step inside 16_25.l2j succeeds.
        let cross_ok = geo
            .slide_move_wyvern((-98_250, 242_000, -3_400), (-98_450, 242_000, -3_400), r)
            .expect("cross result");
        assert_eq!(cross_ok.denied_reason, None);
        assert!(!cross_ok.blocked);
        assert_eq!(cross_ok.end, [-98_450.0, 242_000.0, -3_400.0]);
        let follow_ok = geo
            .slide_move_wyvern((-98_450, 242_000, -3_400), (-98_700, 242_000, -3_400), r)
            .expect("follow-up in .l2j");
        assert_eq!(follow_ok.denied_reason, None);
        assert!(!follow_ok.blocked);
        assert_eq!(follow_ok.end, [-98_700.0, 242_000.0, -3_400.0]);

        // (b2) Crossing 17_25.l2g2 -> 16_25.l2j through wall on 17_25.l2g2 side clamps before x=-98200.
        let cross_wall = geo
            .slide_move_wyvern((-98_100, 240_500, -3_400), (-98_500, 240_500, -3_400), r)
            .expect("wall clamp on .l2g2 side");
        assert_eq!(cross_wall.denied_reason, None);
        assert!(cross_wall.blocked);
        assert!(
            cross_wall.end[0] >= -98_175.0,
            "expected clamp east of x=-98200 + R, got {:?}",
            cross_wall.end
        );

        // (b3) Diving into `.l2j` static water (-3780) clamps onto skim plane (>= -3780 + 30 = -3750).
        let l2j_skim = geo
            .slide_move_wyvern((-99_500, 240_500, -3_500), (-99_500, 240_500, -3_900), r)
            .expect("static water skim on .l2j");
        assert_eq!(l2j_skim.denied_reason, None);
        assert!(l2j_skim.blocked && l2j_skim.hit_water_skim);
        assert!(
            l2j_skim.end[2] >= -3_751.0,
            "expected .l2j water skim >= -3750, got {:?}",
            l2j_skim.end
        );

        // (c) Truly missing region (15, 25) fails closed with MissingRegion (both start=None and fail_closed cross).
        let miss_start = geo
            .slide_move_wyvern((-132_000, 240_500, -3_400), (-132_200, 240_500, -3_400), r)
            .expect("missing start result");
        assert_eq!(
            miss_start.denied_reason,
            Some(l2_geodata_core::WyvernDenyReason::MissingRegion)
        );
        geo.set_fail_closed_missing_regions(true);
        let miss_cross = geo
            .slide_move_wyvern((-131_000, 240_500, -3_400), (-131_200, 240_500, -3_400), r)
            .expect("missing cross fail-closed result");
        assert_eq!(
            miss_cross.denied_reason,
            Some(l2_geodata_core::WyvernDenyReason::MissingRegion)
        );
    }
}
