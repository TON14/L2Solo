//! Zero-dependency pure-safe-Rust runtime representation, `RNM1` codec,
//! inspection helpers, and A* + SSFA funnel pathfinding over `L2G2` Section `0x0003` (`NAVMESH`).

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet, VecDeque};

use crate::detail::NavMeshDetail;
use crate::error::{L2g2Error, Result};
use crate::types::{REGION_WORLD_SIZE, SurfaceTag, read_i16, read_u16, read_u32};

/// Verified hard per-column layer connection cap in the upstream navmesh builder.
pub const RERECAST_MAX_LAYERS: usize = 62;
/// Maximum walkable spans per column allowed in one vertical Z-band (headroom below 62).
pub const MAX_BAND_LAYERS: usize = 48;
/// Payload magic for `L2G2` Section `0x0003` (`NAVMESH`).
pub const NAVMESH_MAGIC: [u8; 4] = *b"RNM1";
pub const NAVMESH_FORMAT_VERSION: u8 = 1;
pub const NAVMESH_HEADER_LEN: usize = 52;

/// `RNM1` header `flags` bit 0 (byte offset `9`): `PolyMeta.flags` bits `1..=3` encode [`PolySourceKind`].
pub const RNM1_FLAG_HAS_SOURCE_KIND: u8 = 1 << 0;
/// `RNM1` header `flags` bit 1 (byte offset `9`): `PolyMeta.flags` bit `4` encodes honest
/// upward-ray/column sky occlusion (NOT semantic `Indoor`, which requires `ZoneInfo`).
pub const RNM1_FLAG_HAS_SKY_OCCLUDED: u8 = 1 << 1;
/// Known `RNM1` header `flags` bits.
pub const RNM1_KNOWN_FLAGS: u8 = RNM1_FLAG_HAS_SOURCE_KIND | RNM1_FLAG_HAS_SKY_OCCLUDED;

/// `PolyMeta.flags` bit `0`: written by the builder when a polygon originated from the flat-chunk
/// shortcut (`is_flat_shortcut`). Reserved — do NOT reuse. `RDO1` consumes zero `PolyMeta.flags`
/// bits; bits `5..=7` remain free.
pub const POLY_FLAG_FLAT_SHORTCUT: u8 = 1 << 0;
/// Bit shift of the 3-bit [`PolySourceKind`] field inside `PolyMeta.flags`.
pub const POLY_FLAG_SOURCE_KIND_SHIFT: u8 = 1;
/// Bit mask of the 3-bit [`PolySourceKind`] field inside `PolyMeta.flags` (`bits 1..=3`).
pub const POLY_FLAG_SOURCE_KIND_MASK: u8 = 0b0000_1110;
/// `PolyMeta.flags` bit `4`: honest upward-ray/column sky occlusion flag when
/// [`RNM1_FLAG_HAS_SKY_OCCLUDED`] is set in the `RNM1` header.
///
/// This records geometric sky occlusion only (NOT semantic `Indoor`, which requires `ZoneInfo`).
pub const POLY_FLAG_SKY_OCCLUDED: u8 = 1 << 4;

/// Build-time source bitmask: `ATerrainInfo` heightmap geometry.
pub const SRC_MASK_TERRAIN: u8 = 1 << 0;
/// Build-time source bitmask: `AStaticMeshActor` collision or render-fallback geometry.
pub const SRC_MASK_STATIC_MESH: u8 = 1 << 1;
/// Build-time source bitmask: static world BSP geometry (`ULevel::Model`).
pub const SRC_MASK_BSP_WORLD: u8 = 1 << 2;
/// Build-time source bitmask: dynamic mover/door geometry.
pub const SRC_MASK_MOVER: u8 = 1 << 3;
/// Build-time source bitmask: `ABlockingVolume` / blocking `APhysicsVolume` geometry.
pub const SRC_MASK_BLOCKING_VOLUME: u8 = 1 << 4;
const SRC_MASK_KNOWN_BITS: u8 = SRC_MASK_TERRAIN
    | SRC_MASK_STATIC_MESH
    | SRC_MASK_BSP_WORLD
    | SRC_MASK_MOVER
    | SRC_MASK_BLOCKING_VOLUME;

/// 3-bit polygon geometry provenance packed into `PolyMeta.flags` bits `1..=3`
/// when `RNM1_FLAG_HAS_SOURCE_KIND` is set in the `RNM1` header.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PolySourceKind {
    Unknown = 0,
    Terrain = 1,
    StaticMesh = 2,
    BspWorld = 3,
    Mover = 4,
    BlockingVolume = 5,
    Mixed = 6,
    Reserved = 7,
}

impl PolySourceKind {
    #[inline]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Unknown,
            1 => Self::Terrain,
            2 => Self::StaticMesh,
            3 => Self::BspWorld,
            4 => Self::Mover,
            5 => Self::BlockingVolume,
            6 => Self::Mixed,
            7 => Self::Reserved,
            _ => Self::Unknown,
        }
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Maps a build-time `SRC_MASK_*` bitfield to a 3-bit [`PolySourceKind`]:
    /// `0` or unknown high bits alone -> `Unknown`, single known bit -> corresponding variant,
    /// two or more known bits -> `Mixed`.
    #[inline]
    pub const fn from_src_mask(mask: u8) -> Self {
        match mask & SRC_MASK_KNOWN_BITS {
            0 => Self::Unknown,
            SRC_MASK_TERRAIN => Self::Terrain,
            SRC_MASK_STATIC_MESH => Self::StaticMesh,
            SRC_MASK_BSP_WORLD => Self::BspWorld,
            SRC_MASK_MOVER => Self::Mover,
            SRC_MASK_BLOCKING_VOLUME => Self::BlockingVolume,
            _ => Self::Mixed,
        }
    }

    #[inline]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Terrain => "terrain",
            Self::StaticMesh => "static_mesh",
            Self::BspWorld => "bsp_world",
            Self::Mover => "mover",
            Self::BlockingVolume => "blocking_volume",
            Self::Mixed => "mixed",
            Self::Reserved => "reserved",
        }
    }
}

/// Sentinel indicating a polygon edge is a solid wall or unlinked chunk boundary.
pub const NO_POLY_NEIGHBOR: u32 = u32::MAX;
/// Portal flag bit: connects polygons across adjacent overlapping vertical Z-bands.
pub const PORTAL_FLAG_VERTICAL: u16 = 1 << 0;
/// Portal flag bit: connects polygons across a horizontal chunk seam.
pub const PORTAL_FLAG_SEAM: u16 = 1 << 1;

/// Default maximum A* nodes expanded when callers do not pass a custom cap.
pub const DEFAULT_MAX_ASTAR_NODES: usize = 16_384;
/// Default hard vertical half-extent (UE2 units) for [`NavMeshData::find_nearest_poly`].
pub const DEFAULT_NEAREST_POLY_HALF_Z: f32 = 64.0;
/// Minimum connected safe-landing polygon count required to prefer a component during
/// wyvern dismount on full-sized regions (filters isolated roof eaves/balconies).
pub const MIN_RELOCATE_COMPONENT_POLYS: usize = 64;

/// Compact quantized vertex (`6 B`): region-local cell coords + exact raw UE2 `z: i16`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NavVertex {
    pub x_cell: u16,
    pub y_cell: u16,
    pub z: i16,
}

/// Compact polygon metadata (`4 B`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PolyMeta {
    pub surface_tag: u8,
    pub flags: u8,
    pub band_id: u16,
}

impl PolyMeta {
    #[inline]
    pub fn tag(&self) -> Result<SurfaceTag> {
        SurfaceTag::from_u8(self.surface_tag)
    }

    /// Reads the 3-bit [`PolySourceKind`] packed in `flags` bits `1..=3`.
    #[inline]
    pub const fn source_kind(&self) -> PolySourceKind {
        PolySourceKind::from_u8((self.flags & POLY_FLAG_SOURCE_KIND_MASK) >> POLY_FLAG_SOURCE_KIND_SHIFT)
    }

    /// Sets the 3-bit [`PolySourceKind`] packed in `flags` bits `1..=3`, leaving all other bits untouched.
    #[inline]
    pub fn set_source_kind(&mut self, kind: PolySourceKind) {
        self.flags = (self.flags & !POLY_FLAG_SOURCE_KIND_MASK)
            | ((kind.as_u8() << POLY_FLAG_SOURCE_KIND_SHIFT) & POLY_FLAG_SOURCE_KIND_MASK);
    }

    /// Reads the upward-ray/column sky occlusion bit (`flags` bit `4`).
    ///
    /// This reflects geometric sky occlusion only (NOT semantic `Indoor`, which requires `ZoneInfo`).
    #[inline]
    pub const fn is_sky_occluded(&self) -> bool {
        (self.flags & POLY_FLAG_SKY_OCCLUDED) != 0
    }

    /// Sets or clears the upward-ray/column sky occlusion bit (`flags` bit `4`), leaving all
    /// other bits untouched.
    ///
    /// This reflects geometric sky occlusion only (NOT semantic `Indoor`, which requires `ZoneInfo`).
    #[inline]
    pub fn set_sky_occluded(&mut self, occluded: bool) {
        if occluded {
            self.flags |= POLY_FLAG_SKY_OCCLUDED;
        } else {
            self.flags &= !POLY_FLAG_SKY_OCCLUDED;
        }
    }
}

/// Directional link connecting polygons across overlapping vertical Z-bands or chunk seams.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NavPortal {
    pub from_poly: u32,
    pub to_poly: u32,
    pub x_cell: u16,
    pub y_cell: u16,
    pub z_mid: i16,
    pub flags: u16,
}

/// Read-only inspection view returned by [`NavMeshData::poly_info`].
#[derive(Clone, Debug, PartialEq)]
pub struct PolyInfo {
    pub poly_id: u32,
    pub surface_tag: SurfaceTag,
    pub min_clearance: u16,
    pub flags: u8,
    pub band_id: u16,
    pub center_raw: [f32; 3],
    pub vert_indices: Vec<u32>,
    pub neighbors: Vec<u32>,
    pub portal_count: usize,
}

/// Result of an A* + SSFA funnel pathfinding query (pure `std`, no serde).
#[derive(Clone, Debug, PartialEq)]
pub struct NavPathResult {
    pub waypoints: Vec<[f32; 3]>,
    pub poly_path: Vec<u32>,
    pub expanded_nodes: usize,
    pub raw_poly_len: f32,
    pub smoothed_len: f32,
}

/// Lightweight summary returned by [`NavMeshData::find_path_with_scratch`].
/// Waypoints and polygon corridor are stored in [`QueryScratch::waypoints`] and
/// [`QueryScratch::poly_path`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NavPathSummary {
    pub expanded_nodes: usize,
    pub raw_poly_len: f32,
    pub smoothed_len: f32,
}

/// Reusable generation-stamped A* + SSFA funnel scratch buffers for zero-allocation
/// steady-state pathfinding queries on [`NavMeshData`].
#[derive(Clone, Debug, Default)]
pub struct QueryScratch {
    epoch: u32,
    node_gen: Vec<u32>,
    g_score: Vec<f32>,
    came_from_poly: Vec<u32>,
    came_from_portal: Vec<u32>,
    open: BinaryHeap<AStarNode>,
    rev_polys: Vec<u32>,
    rev_portals: Vec<u32>,
    funnel_segs: Vec<([f32; 3], [f32; 3], bool)>,
    ssfa_portals: Vec<([f32; 3], [f32; 3])>,
    pub poly_path: Vec<u32>,
    pub waypoints: Vec<[f32; 3]>,
}

impl QueryScratch {
    /// Creates an empty scratch buffer (allocates lazily on first query).
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Pre-allocates generation-stamped node arrays for a NavMesh with `poly_count` polygons
    /// so steady-state queries perform zero heap allocations.
    pub fn with_poly_capacity(poly_count: usize) -> Self {
        let mut s = Self {
            epoch: 0,
            node_gen: vec![0; poly_count],
            g_score: vec![f32::INFINITY; poly_count],
            came_from_poly: vec![NO_POLY_NEIGHBOR; poly_count],
            came_from_portal: vec![u32::MAX; poly_count],
            open: BinaryHeap::with_capacity(poly_count.clamp(16, 1024)),
            rev_polys: Vec::with_capacity(64),
            rev_portals: Vec::with_capacity(64),
            funnel_segs: Vec::with_capacity(64),
            ssfa_portals: Vec::with_capacity(64),
            poly_path: Vec::with_capacity(64),
            waypoints: Vec::with_capacity(64),
        };
        s.rev_polys.clear();
        s
    }

    /// Returns the smoothed waypoints computed by the most recent successful query.
    #[inline]
    pub fn waypoints(&self) -> &[[f32; 3]] {
        &self.waypoints
    }

    /// Returns the polygon corridor computed by the most recent successful query.
    #[inline]
    pub fn poly_path(&self) -> &[u32] {
        &self.poly_path
    }

    /// Total heap-backed buffer capacity in bytes across all internal scratch collections.
    #[inline]
    pub fn buffer_bytes(&self) -> usize {
        self.node_gen.capacity() * std::mem::size_of::<u32>()
            + self.g_score.capacity() * std::mem::size_of::<f32>()
            + self.came_from_poly.capacity() * std::mem::size_of::<u32>()
            + self.came_from_portal.capacity() * std::mem::size_of::<u32>()
            + self.open.capacity() * std::mem::size_of::<AStarNode>()
            + self.rev_polys.capacity() * std::mem::size_of::<u32>()
            + self.rev_portals.capacity() * std::mem::size_of::<u32>()
            + self.funnel_segs.capacity() * std::mem::size_of::<([f32; 3], [f32; 3], bool)>()
            + self.ssfa_portals.capacity() * std::mem::size_of::<([f32; 3], [f32; 3])>()
            + self.poly_path.capacity() * std::mem::size_of::<u32>()
            + self.waypoints.capacity() * std::mem::size_of::<[f32; 3]>()
    }

    #[inline]
    fn begin(&mut self, poly_count: usize) -> u32 {
        if self.node_gen.len() < poly_count {
            self.node_gen.resize(poly_count, 0);
            self.g_score.resize(poly_count, f32::INFINITY);
            self.came_from_poly.resize(poly_count, NO_POLY_NEIGHBOR);
            self.came_from_portal.resize(poly_count, u32::MAX);
        }
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.node_gen.fill(0);
            self.epoch = 1;
        }
        self.open.clear();
        self.rev_polys.clear();
        self.rev_portals.clear();
        self.funnel_segs.clear();
        self.ssfa_portals.clear();
        self.poly_path.clear();
        self.waypoints.clear();
        self.epoch
    }
}

/// Runtime multi-layer convex polygon navigation mesh (`RNM1` v1).
#[derive(Clone, Debug)]
pub struct NavMeshData {
    pub rx: u8,
    pub ry: u8,
    pub cs: u8,
    pub ch: u8,
    pub flags: u8,
    pub max_climb: u16,
    pub min_clearance: u16,
    pub spatial_grid_side: u16,
    pub vertices: Vec<NavVertex>,
    pub poly_vert_offsets: Vec<u32>,
    pub poly_verts: Vec<u32>,
    pub poly_neighbors: Vec<u32>,
    pub poly_meta: Vec<PolyMeta>,
    pub portals: Vec<NavPortal>,
    pub spatial_offsets: Vec<u32>,
    pub spatial_polys: Vec<u32>,
    pub band_count: usize,
    pub max_layers_observed: usize,
    pub max_raw_layers_in_section: usize,
    pub layers_dropped: usize,
    pub neighbor_links: usize,
    pub vertical_portals: usize,
    pub seam_portals: usize,
}

impl NavMeshData {
    /// Returns the world origin `(ox, oy)` in raw UE2 units for this region.
    #[inline]
    pub fn region_origin(&self) -> (f32, f32) {
        (
            ((i32::from(self.rx) - 20) * REGION_WORLD_SIZE) as f32,
            ((i32::from(self.ry) - 18) * REGION_WORLD_SIZE) as f32,
        )
    }

    #[inline]
    pub fn poly_count(&self) -> usize {
        self.poly_meta.len()
    }

    #[inline]
    pub fn vert_count(&self) -> usize {
        self.vertices.len()
    }

    /// Returns `true` when `RNM1_FLAG_HAS_SOURCE_KIND` (header `flags` bit 0) is set.
    #[inline]
    pub const fn has_source_kind(&self) -> bool {
        (self.flags & RNM1_FLAG_HAS_SOURCE_KIND) != 0
    }

    /// Returns the provenance [`PolySourceKind`] for `poly_id` if in bounds.
    ///
    /// Legacy `RNM1` sections without `RNM1_FLAG_HAS_SOURCE_KIND` return
    /// `Some(PolySourceKind::Unknown)` for valid polygon indices so unrelated
    /// legacy flag bits are never misinterpreted.
    #[inline]
    pub fn poly_source_kind(&self, poly_id: u32) -> Option<PolySourceKind> {
        let meta = self.poly_meta.get(poly_id as usize)?;
        if self.has_source_kind() {
            Some(meta.source_kind())
        } else {
            Some(PolySourceKind::Unknown)
        }
    }

    /// Returns polygon counts indexed by `PolySourceKind as usize` (`0..=7`).
    pub fn source_kind_counts(&self) -> [u64; 8] {
        let mut counts = [0u64; 8];
        if !self.has_source_kind() {
            counts[PolySourceKind::Unknown.as_u8() as usize] = self.poly_meta.len() as u64;
            return counts;
        }
        for m in &self.poly_meta {
            counts[m.source_kind().as_u8() as usize] += 1;
        }
        counts
    }

    /// Returns `true` when `RNM1_FLAG_HAS_SKY_OCCLUDED` (header `flags` bit 1) is set.
    ///
    /// Sky occlusion is an honest upward-ray/column check (NOT semantic `Indoor`, which requires
    /// `ZoneInfo`).
    #[inline]
    pub const fn has_sky_occluded(&self) -> bool {
        (self.flags & RNM1_FLAG_HAS_SKY_OCCLUDED) != 0
    }

    /// Returns whether `poly_id` is sky-occluded when [`RNM1_FLAG_HAS_SKY_OCCLUDED`] is set and
    /// `poly_id` is in bounds, or `None` for legacy sections without the flag or out-of-range ids.
    ///
    /// Sky occlusion is an honest upward-ray/column check (NOT semantic `Indoor`, which requires
    /// `ZoneInfo`).
    #[inline]
    pub fn poly_sky_occluded(&self, poly_id: u32) -> Option<bool> {
        if !self.has_sky_occluded() {
            return None;
        }
        self.poly_meta
            .get(poly_id as usize)
            .map(PolyMeta::is_sky_occluded)
    }

    /// Counts polygons with [`POLY_FLAG_SKY_OCCLUDED`] set when [`RNM1_FLAG_HAS_SKY_OCCLUDED`] is
    /// advertised; returns `0` for legacy sections without the flag.
    ///
    /// Sky occlusion is an honest upward-ray/column check (NOT semantic `Indoor`, which requires
    /// `ZoneInfo`).
    #[inline]
    pub fn sky_occluded_count(&self) -> usize {
        if !self.has_sky_occluded() {
            return 0;
        }
        self.poly_meta
            .iter()
            .filter(|m| m.is_sky_occluded())
            .count()
    }

    #[inline]
    pub fn vertex_world(&self, vid: u32) -> [f32; 3] {
        let (ox, oy) = self.region_origin();
        let v = self.vertices[vid as usize];
        let cs = f32::from(self.cs);
        [
            ox + f32::from(v.x_cell) * cs,
            oy + f32::from(v.y_cell) * cs,
            f32::from(v.z),
        ]
    }

    #[inline]
    pub fn poly_vert_indices(&self, pid: u32) -> &[u32] {
        let a = self.poly_vert_offsets[pid as usize] as usize;
        let b = self.poly_vert_offsets[pid as usize + 1] as usize;
        &self.poly_verts[a..b]
    }

    #[inline]
    pub fn poly_neighbors(&self, pid: u32) -> &[u32] {
        let a = self.poly_vert_offsets[pid as usize] as usize;
        let b = self.poly_vert_offsets[pid as usize + 1] as usize;
        &self.poly_neighbors[a..b]
    }

    /// Returns all outgoing portals for polygon `pid` (binary search over sorted slice).
    #[inline]
    pub fn poly_portals(&self, pid: u32) -> &[NavPortal] {
        let start = self.portals.partition_point(|p| p.from_poly < pid);
        let mut end = start;
        while end < self.portals.len() && self.portals[end].from_poly == pid {
            end += 1;
        }
        &self.portals[start..end]
    }

    /// Returns the world-space vertices of polygon `pid`.
    pub fn poly_verts_raw(&self, pid: u32) -> Option<Vec<[f32; 3]>> {
        if pid as usize >= self.poly_meta.len() {
            return None;
        }
        Some(
            self.poly_vert_indices(pid)
                .iter()
                .map(|&vi| self.vertex_world(vi))
                .collect(),
        )
    }

    /// Returns inspection metadata for polygon `pid`.
    pub fn poly_info(&self, pid: u32) -> Option<PolyInfo> {
        let meta = *self.poly_meta.get(pid as usize)?;
        let surface_tag = SurfaceTag::from_u8(meta.surface_tag).ok()?;
        let vert_indices = self.poly_vert_indices(pid).to_vec();
        let neighbors = self.poly_neighbors(pid).to_vec();
        let portal_count = self.poly_portals(pid).len();
        Some(PolyInfo {
            poly_id: pid,
            surface_tag,
            min_clearance: self.min_clearance,
            flags: meta.flags,
            band_id: meta.band_id,
            center_raw: self.poly_centroid(pid),
            vert_indices,
            neighbors,
            portal_count,
        })
    }

    /// Exact measured heap + struct bytes held by this NavMesh.
    pub fn ram_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.vertices.capacity() * std::mem::size_of::<NavVertex>()
            + self.poly_vert_offsets.capacity() * std::mem::size_of::<u32>()
            + self.poly_verts.capacity() * std::mem::size_of::<u32>()
            + self.poly_neighbors.capacity() * std::mem::size_of::<u32>()
            + self.poly_meta.capacity() * std::mem::size_of::<PolyMeta>()
            + self.portals.capacity() * std::mem::size_of::<NavPortal>()
            + self.spatial_offsets.capacity() * std::mem::size_of::<u32>()
            + self.spatial_polys.capacity() * std::mem::size_of::<u32>()
    }

    /// Exact encoded payload byte length for Section `0x0003`.
    pub fn serialized_bytes(&self) -> usize {
        NAVMESH_HEADER_LEN
            + self.vertices.len() * 6
            + self.poly_vert_offsets.len() * 4
            + self.poly_verts.len() * 4
            + self.poly_neighbors.len() * 4
            + self.poly_meta.len() * 4
            + self.portals.len() * 16
            + self.spatial_offsets.len() * 4
            + self.spatial_polys.len() * 4
    }

    /// Encodes Section `0x0003` (`RNM1`) payload bytes.
    pub fn encode_payload(&self, out: &mut Vec<u8>) {
        out.reserve(self.serialized_bytes());
        out.extend_from_slice(&NAVMESH_MAGIC);
        out.push(NAVMESH_FORMAT_VERSION);
        out.push(self.rx);
        out.push(self.ry);
        out.push(self.cs);
        out.push(self.ch);
        out.push(self.flags);
        out.extend_from_slice(&self.max_climb.to_le_bytes());
        out.extend_from_slice(&self.min_clearance.to_le_bytes());
        out.extend_from_slice(&self.spatial_grid_side.to_le_bytes());
        out.extend_from_slice(&(self.vertices.len() as u32).to_le_bytes());
        out.extend_from_slice(&(self.poly_meta.len() as u32).to_le_bytes());
        out.extend_from_slice(&(self.poly_verts.len() as u32).to_le_bytes());
        out.extend_from_slice(&(self.portals.len() as u32).to_le_bytes());
        out.extend_from_slice(&(self.spatial_polys.len() as u32).to_le_bytes());
        out.extend_from_slice(&(self.band_count as u32).to_le_bytes());
        out.extend_from_slice(&(self.max_layers_observed as u32).to_le_bytes());
        out.extend_from_slice(&(self.layers_dropped as u32).to_le_bytes());
        out.extend_from_slice(&(self.max_raw_layers_in_section as u32).to_le_bytes());

        for v in &self.vertices {
            out.extend_from_slice(&v.x_cell.to_le_bytes());
            out.extend_from_slice(&v.y_cell.to_le_bytes());
            out.extend_from_slice(&v.z.to_le_bytes());
        }
        for &o in &self.poly_vert_offsets {
            out.extend_from_slice(&o.to_le_bytes());
        }
        for &vi in &self.poly_verts {
            out.extend_from_slice(&vi.to_le_bytes());
        }
        for &ni in &self.poly_neighbors {
            out.extend_from_slice(&ni.to_le_bytes());
        }
        for m in &self.poly_meta {
            out.push(m.surface_tag);
            out.push(m.flags);
            out.extend_from_slice(&m.band_id.to_le_bytes());
        }
        for p in &self.portals {
            out.extend_from_slice(&p.from_poly.to_le_bytes());
            out.extend_from_slice(&p.to_poly.to_le_bytes());
            out.extend_from_slice(&p.x_cell.to_le_bytes());
            out.extend_from_slice(&p.y_cell.to_le_bytes());
            out.extend_from_slice(&p.z_mid.to_le_bytes());
            out.extend_from_slice(&p.flags.to_le_bytes());
        }
        for &o in &self.spatial_offsets {
            out.extend_from_slice(&o.to_le_bytes());
        }
        for &pi in &self.spatial_polys {
            out.extend_from_slice(&pi.to_le_bytes());
        }
    }

    /// Validates `RNM1` header flags and per-polygon metadata invariants, then encodes payload bytes.
    pub fn try_encode_payload(&self, out: &mut Vec<u8>) -> Result<()> {
        if (self.flags & !RNM1_KNOWN_FLAGS) != 0 {
            return Err(L2g2Error::format(format!(
                "NAVMESH unsupported flags {:#04x}",
                self.flags
            )));
        }
        for (pid, m) in self.poly_meta.iter().enumerate() {
            let _ = SurfaceTag::from_u8(m.surface_tag)?;
            if self.has_source_kind() && m.source_kind() == PolySourceKind::Reserved {
                return Err(L2g2Error::format(format!(
                    "NAVMESH poly {pid} uses reserved PolySourceKind value 7"
                )));
            }
        }
        self.encode_payload(out);
        Ok(())
    }

    /// Strictly decodes and validates Section `0x0003` (`RNM1`), including `surface_tag <= 5`.
    pub fn decode_payload(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < NAVMESH_HEADER_LEN {
            return Err(L2g2Error::format(format!(
                "NAVMESH payload too short: {} bytes",
                bytes.len()
            )));
        }
        if bytes[0..4] != NAVMESH_MAGIC {
            return Err(L2g2Error::format("NAVMESH invalid magic"));
        }
        if bytes[4] != NAVMESH_FORMAT_VERSION {
            return Err(L2g2Error::format(format!(
                "NAVMESH unsupported format version {}",
                bytes[4]
            )));
        }
        let rx = bytes[5];
        let ry = bytes[6];
        let cs = bytes[7];
        let ch = bytes[8];
        let flags = bytes[9];
        if (flags & !RNM1_KNOWN_FLAGS) != 0 {
            return Err(L2g2Error::format(format!(
                "NAVMESH unsupported flags {flags:#04x}"
            )));
        }
        let has_source_kind = (flags & RNM1_FLAG_HAS_SOURCE_KIND) != 0;
        if !matches!(cs, 4 | 8 | 16) || !matches!(ch, 1 | 2 | 4) {
            return Err(L2g2Error::format(format!(
                "NAVMESH invalid cs={cs} ch={ch}"
            )));
        }
        let max_climb = read_u16(bytes, 10)?;
        let min_clearance = read_u16(bytes, 12)?;
        let spatial_grid_side = read_u16(bytes, 14)?;
        if spatial_grid_side == 0 || spatial_grid_side > 512 {
            return Err(L2g2Error::format(format!(
                "NAVMESH invalid spatial_grid_side={spatial_grid_side}"
            )));
        }
        let vert_count = read_u32(bytes, 16)? as usize;
        let poly_count = read_u32(bytes, 20)? as usize;
        let edge_count = read_u32(bytes, 24)? as usize;
        let portal_count = read_u32(bytes, 28)? as usize;
        let spatial_entry_count = read_u32(bytes, 32)? as usize;
        let band_count = read_u32(bytes, 36)? as usize;
        let max_layers_observed = read_u32(bytes, 40)? as usize;
        let layers_dropped = read_u32(bytes, 44)? as usize;
        let max_raw_layers_in_section = read_u32(bytes, 48)? as usize;

        let grid_cells = (spatial_grid_side as usize)
            .checked_mul(spatial_grid_side as usize)
            .ok_or_else(|| L2g2Error::format("NAVMESH grid overflow"))?;
        let expected_len = NAVMESH_HEADER_LEN
            .checked_add(
                vert_count
                    .checked_mul(6)
                    .ok_or_else(|| L2g2Error::format("NAVMESH vertex length overflow"))?,
            )
            .and_then(|x| x.checked_add(poly_count.checked_add(1)?.checked_mul(4)?))
            .and_then(|x| x.checked_add(edge_count.checked_mul(4)?))
            .and_then(|x| x.checked_add(edge_count.checked_mul(4)?))
            .and_then(|x| x.checked_add(poly_count.checked_mul(4)?))
            .and_then(|x| x.checked_add(portal_count.checked_mul(16)?))
            .and_then(|x| x.checked_add(grid_cells.checked_add(1)?.checked_mul(4)?))
            .and_then(|x| x.checked_add(spatial_entry_count.checked_mul(4)?))
            .ok_or_else(|| L2g2Error::format("NAVMESH length overflow"))?;
        if bytes.len() != expected_len {
            return Err(L2g2Error::format(format!(
                "NAVMESH length mismatch: got {} bytes, expected {expected_len}",
                bytes.len()
            )));
        }

        let mut off = NAVMESH_HEADER_LEN;
        let mut vertices = Vec::with_capacity(vert_count);
        for _ in 0..vert_count {
            vertices.push(NavVertex {
                x_cell: read_u16(bytes, off)?,
                y_cell: read_u16(bytes, off + 2)?,
                z: read_i16(bytes, off + 4)?,
            });
            off += 6;
        }

        let mut poly_vert_offsets = Vec::with_capacity(poly_count + 1);
        for _ in 0..=poly_count {
            poly_vert_offsets.push(read_u32(bytes, off)?);
            off += 4;
        }
        if poly_vert_offsets[0] != 0
            || *poly_vert_offsets.last().unwrap_or(&0) as usize != edge_count
        {
            return Err(L2g2Error::format(
                "NAVMESH invalid poly_vert_offsets endpoints",
            ));
        }
        for w in poly_vert_offsets.windows(2) {
            if w[1] < w[0] || (w[1] - w[0]) < 3 {
                return Err(L2g2Error::format(
                    "NAVMESH polygon with < 3 vertices or non-monotonic offsets",
                ));
            }
        }

        let mut poly_verts = Vec::with_capacity(edge_count);
        for _ in 0..edge_count {
            let vi = read_u32(bytes, off)?;
            if vi as usize >= vert_count {
                return Err(L2g2Error::format(format!(
                    "NAVMESH vertex index {vi} >= {vert_count}"
                )));
            }
            poly_verts.push(vi);
            off += 4;
        }

        let mut poly_neighbors = Vec::with_capacity(edge_count);
        let mut neighbor_links = 0usize;
        for _ in 0..edge_count {
            let ni = read_u32(bytes, off)?;
            if ni != NO_POLY_NEIGHBOR {
                if ni as usize >= poly_count {
                    return Err(L2g2Error::format(format!(
                        "NAVMESH neighbor poly index {ni} >= {poly_count}"
                    )));
                }
                neighbor_links += 1;
            }
            poly_neighbors.push(ni);
            off += 4;
        }

        let mut poly_meta = Vec::with_capacity(poly_count);
        for pid in 0..poly_count {
            let raw_tag = bytes[off];
            // Strict canonical range check (`0..=5`).
            let _ = SurfaceTag::from_u8(raw_tag)?;
            let meta = PolyMeta {
                surface_tag: raw_tag,
                flags: bytes[off + 1],
                band_id: read_u16(bytes, off + 2)?,
            };
            if has_source_kind && meta.source_kind() == PolySourceKind::Reserved {
                return Err(L2g2Error::format(format!(
                    "NAVMESH poly {pid} uses reserved PolySourceKind value 7"
                )));
            }
            poly_meta.push(meta);
            off += 4;
        }

        let mut portals = Vec::with_capacity(portal_count);
        let mut vertical_portals = 0usize;
        let mut seam_portals = 0usize;
        for _ in 0..portal_count {
            let from_poly = read_u32(bytes, off)?;
            let to_poly = read_u32(bytes, off + 4)?;
            if from_poly as usize >= poly_count || to_poly as usize >= poly_count {
                return Err(L2g2Error::format("NAVMESH portal poly index out of range"));
            }
            let pflags = read_u16(bytes, off + 14)?;
            if (pflags & PORTAL_FLAG_VERTICAL) != 0 {
                vertical_portals += 1;
            }
            if (pflags & PORTAL_FLAG_SEAM) != 0 {
                seam_portals += 1;
            }
            portals.push(NavPortal {
                from_poly,
                to_poly,
                x_cell: read_u16(bytes, off + 8)?,
                y_cell: read_u16(bytes, off + 10)?,
                z_mid: read_i16(bytes, off + 12)?,
                flags: pflags,
            });
            off += 16;
        }
        portals.sort_unstable_by_key(|p| (p.from_poly, p.to_poly, p.flags));

        let mut spatial_offsets = Vec::with_capacity(grid_cells + 1);
        for _ in 0..=grid_cells {
            spatial_offsets.push(read_u32(bytes, off)?);
            off += 4;
        }
        if spatial_offsets[0] != 0
            || *spatial_offsets.last().unwrap_or(&0) as usize != spatial_entry_count
        {
            return Err(L2g2Error::format(
                "NAVMESH invalid spatial_offsets endpoints",
            ));
        }
        for w in spatial_offsets.windows(2) {
            if w[1] < w[0] {
                return Err(L2g2Error::format("NAVMESH non-monotonic spatial_offsets"));
            }
        }

        let mut spatial_polys = Vec::with_capacity(spatial_entry_count);
        for _ in 0..spatial_entry_count {
            let pi = read_u32(bytes, off)?;
            if pi as usize >= poly_count {
                return Err(L2g2Error::format(format!(
                    "NAVMESH spatial poly index {pi} >= {poly_count}"
                )));
            }
            spatial_polys.push(pi);
            off += 4;
        }

        Ok(Self {
            rx,
            ry,
            cs,
            ch,
            flags,
            max_climb,
            min_clearance,
            spatial_grid_side,
            vertices,
            poly_vert_offsets,
            poly_verts,
            poly_neighbors,
            poly_meta,
            portals,
            spatial_offsets,
            spatial_polys,
            band_count,
            max_layers_observed,
            max_raw_layers_in_section,
            layers_dropped,
            neighbor_links,
            vertical_portals,
            seam_portals,
        })
    }

    /// Computes centroid `[x, y, z]` of polygon `pid` in raw UE2 world space.
    pub fn poly_centroid(&self, pid: u32) -> [f32; 3] {
        let a = self.poly_vert_offsets[pid as usize] as usize;
        let b = self.poly_vert_offsets[pid as usize + 1] as usize;
        let mut sx = 0.0f32;
        let mut sy = 0.0f32;
        let mut sz = 0.0f32;
        for &vi in &self.poly_verts[a..b] {
            let p = self.vertex_world(vi);
            sx += p[0];
            sy += p[1];
            sz += p[2];
        }
        let inv = 1.0 / (b - a).max(1) as f32;
        [sx * inv, sy * inv, sz * inv]
    }

    /// Interpolates the Z height on convex polygon `pid` at `(px, py)` via triangle fan barycentrics.
    /// Falls back to centroid Z if the point lies slightly outside fan edges due to float rounding.
    pub fn poly_z_at_xy(&self, pid: u32, px: f32, py: f32) -> f32 {
        let a = self.poly_vert_offsets[pid as usize] as usize;
        let b = self.poly_vert_offsets[pid as usize + 1] as usize;
        let n = b - a;
        if n < 3 {
            return self.poly_centroid(pid)[2];
        }
        let v0 = self.vertex_world(self.poly_verts[a]);
        for i in 1..n - 1 {
            let v1 = self.vertex_world(self.poly_verts[a + i]);
            let v2 = self.vertex_world(self.poly_verts[a + i + 1]);
            let area = triarea2(v0, v1, v2);
            if area.abs() < 1e-6 {
                continue;
            }
            let inv = area.recip();
            let w0 = triarea2([px, py, 0.0], v1, v2) * inv;
            let w1 = triarea2(v0, [px, py, 0.0], v2) * inv;
            let w2 = 1.0 - w0 - w1;
            if w0 >= -1e-3 && w1 >= -1e-3 && w2 >= -1e-3 {
                return w0 * v0[2] + w1 * v1[2] + w2 * v2[2];
            }
        }
        self.poly_centroid(pid)[2]
    }

    /// Returns the Z height on polygon `pid` at `(px, py)`, preferring `RDM1` detail
    /// barycentrics when `detail` is provided and falling back to coarse [`Self::poly_z_at_xy`].
    #[inline]
    pub fn poly_surface_z_at_xy(
        &self,
        pid: u32,
        px: f32,
        py: f32,
        detail: Option<&NavMeshDetail>,
    ) -> f32 {
        if let Some(d) = detail
            && let Some(z) = d.sample_poly_z_at_xy(pid, px, py)
        {
            return z;
        }
        self.poly_z_at_xy(pid, px, py)
    }

    /// Returns `(z_min, z_max)` across vertices of polygon `pid`.
    pub fn poly_z_bounds(&self, pid: u32) -> (f32, f32) {
        let mut zmin = f32::INFINITY;
        let mut zmax = f32::NEG_INFINITY;
        for &vi in self.poly_vert_indices(pid) {
            let z = self.vertex_world(vi)[2];
            zmin = zmin.min(z);
            zmax = zmax.max(z);
        }
        (zmin, zmax)
    }

    /// Returns `true` if `(px, py)` lies inside or on the boundary of convex polygon `pid`.
    pub fn point_in_poly_xy(&self, pid: u32, px: f32, py: f32) -> bool {
        let a = self.poly_vert_offsets[pid as usize] as usize;
        let b = self.poly_vert_offsets[pid as usize + 1] as usize;
        let n = b - a;
        if n < 3 {
            return false;
        }
        let mut pos_sign = false;
        let mut neg_sign = false;
        for i in 0..n {
            let p0 = self.vertex_world(self.poly_verts[a + i]);
            let p1 = self.vertex_world(self.poly_verts[a + (i + 1) % n]);
            let cr = (p1[0] - p0[0]) * (py - p0[1]) - (p1[1] - p0[1]) * (px - p0[0]);
            if cr > 1e-3 {
                pos_sign = true;
            } else if cr < -1e-3 {
                neg_sign = true;
            }
            if pos_sign && neg_sign {
                return false;
            }
        }
        true
    }

    /// Finds the polygon containing `(pos_raw[0], pos_raw[1])` whose surface Z is closest
    /// to `pos_raw[2]` within `z_tol` UE2 units.
    #[inline]
    pub fn find_poly_containing_xy_near_z(&self, pos_raw: [f32; 3], z_tol: f32) -> Option<u32> {
        self.find_poly_containing_xy_near_z_with_detail(pos_raw, z_tol, None)
    }

    /// Finds the polygon containing `(pos_raw[0], pos_raw[1])` whose surface Z (from `detail`
    /// when present, else coarse `poly_z_at_xy`) is closest to `pos_raw[2]` within `z_tol`.
    #[inline]
    pub fn find_poly_containing_xy_near_z_with_detail(
        &self,
        pos_raw: [f32; 3],
        z_tol: f32,
        detail: Option<&NavMeshDetail>,
    ) -> Option<u32> {
        self.find_poly_containing_xy_near_z_with_detail_tol(pos_raw, detail, |_| z_tol)
    }

    /// Finds the polygon containing `(pos_raw[0], pos_raw[1])` whose surface Z (from `detail`
    /// when present, else coarse `poly_z_at_xy`) is closest to `pos_raw[2]` within the
    /// per-polygon tolerance returned by `tol_for_poly`.
    pub fn find_poly_containing_xy_near_z_with_detail_tol<FT>(
        &self,
        pos_raw: [f32; 3],
        detail: Option<&NavMeshDetail>,
        tol_for_poly: FT,
    ) -> Option<u32>
    where
        FT: Fn(u32) -> f32,
    {
        if self.poly_meta.is_empty() {
            return None;
        }
        let (ox, oy) = self.region_origin();
        let grid_side = self.spatial_grid_side as i32;
        let cell_world = REGION_WORLD_SIZE as f32 / grid_side as f32;
        let gx = ((pos_raw[0] - ox) / cell_world).floor() as i32;
        let gy = ((pos_raw[1] - oy) / cell_world).floor() as i32;
        if gx < 0 || gx >= grid_side || gy < 0 || gy >= grid_side {
            return None;
        }
        let cell = (gx as usize) * (grid_side as usize) + (gy as usize);
        let a = self.spatial_offsets[cell] as usize;
        let b = self.spatial_offsets[cell + 1] as usize;
        let mut best: Option<(u32, f32)> = None;
        for &pid in &self.spatial_polys[a..b] {
            if self.point_in_poly_xy(pid, pos_raw[0], pos_raw[1]) {
                let pz = self.poly_surface_z_at_xy(pid, pos_raw[0], pos_raw[1], detail);
                let dz = (pz - pos_raw[2]).abs();
                if dz <= tol_for_poly(pid) && best.is_none_or(|(_, bd)| dz < bd) {
                    best = Some((pid, dz));
                }
            }
        }
        best.map(|(p, _)| p)
    }

    /// Finds the nearest polygon containing (or within `max_snap_xy`) world point `pos_raw`,
    /// capped vertically at [`DEFAULT_NEAREST_POLY_HALF_Z`].
    #[inline]
    pub fn find_nearest_poly(&self, pos_raw: [f32; 3], max_snap_xy: f32) -> Option<u32> {
        self.find_nearest_poly_bounded(pos_raw, max_snap_xy, DEFAULT_NEAREST_POLY_HALF_Z)
            .map(|(pid, _)| pid)
    }

    /// Finds the nearest polygon containing (or within `max_snap_xy`) world point `pos_raw`,
    /// capped vertically at [`DEFAULT_NEAREST_POLY_HALF_Z`] and evaluating surface Z from
    /// `detail` when present.
    #[inline]
    pub fn find_nearest_poly_with_detail(
        &self,
        pos_raw: [f32; 3],
        max_snap_xy: f32,
        detail: Option<&NavMeshDetail>,
    ) -> Option<u32> {
        self.find_nearest_poly_bounded_with_detail_and_filter(
            pos_raw,
            max_snap_xy,
            DEFAULT_NEAREST_POLY_HALF_Z,
            detail,
            |_, _, _| true,
        )
        .map(|(pid, _)| pid)
    }

    /// Finds the nearest polygon within horizontal distance `half_xy` and hard vertical
    /// cap `half_z`, scoring by closest boundary/interior point with zero heap allocations.
    /// Returns `(poly_id, closest_pt_raw)`.
    #[inline]
    pub fn find_nearest_poly_bounded(
        &self,
        pos_raw: [f32; 3],
        half_xy: f32,
        half_z: f32,
    ) -> Option<(u32, [f32; 3])> {
        self.find_nearest_poly_bounded_with_filter(pos_raw, half_xy, half_z, |_, _, _| true)
    }

    /// Finds the nearest polygon within horizontal distance `half_xy` and hard vertical
    /// cap `half_z` accepted by `allow_poly(poly_id, closest_pt_raw, tag)`.
    /// Uses a fixed-size `[u32; 32]` dedup buffer for zero heap allocations.
    #[inline]
    pub fn find_nearest_poly_bounded_with_filter<F>(
        &self,
        pos_raw: [f32; 3],
        half_xy: f32,
        half_z: f32,
        allow_poly: F,
    ) -> Option<(u32, [f32; 3])>
    where
        F: FnMut(u32, [f32; 3], SurfaceTag) -> bool,
    {
        self.find_nearest_poly_bounded_with_detail_and_filter(
            pos_raw,
            half_xy,
            half_z,
            None,
            allow_poly,
        )
    }

    /// Finds the nearest polygon within horizontal distance `half_xy` and hard vertical
    /// cap `half_z` accepted by `allow_poly(poly_id, closest_pt_raw, tag)`, evaluating
    /// surface Z from `detail` when present. Uses a fixed-size `[u32; 32]` dedup buffer
    /// for zero heap allocations.
    pub fn find_nearest_poly_bounded_with_detail_and_filter<F>(
        &self,
        pos_raw: [f32; 3],
        half_xy: f32,
        half_z: f32,
        detail: Option<&NavMeshDetail>,
        mut allow_poly: F,
    ) -> Option<(u32, [f32; 3])>
    where
        F: FnMut(u32, [f32; 3], SurfaceTag) -> bool,
    {
        if self.poly_meta.is_empty()
            || !half_xy.is_finite()
            || half_xy < 0.0
            || !half_z.is_finite()
            || half_z < 0.0
        {
            return None;
        }
        let (ox, oy) = self.region_origin();
        let grid_side = self.spatial_grid_side as i32;
        let cell_world = REGION_WORLD_SIZE as f32 / grid_side as f32;
        let gx = ((pos_raw[0] - ox) / cell_world).floor() as i32;
        let gy = ((pos_raw[1] - oy) / cell_world).floor() as i32;
        let radius = ((half_xy / cell_world).ceil() as i32).clamp(0, 8);

        let mut seen = [u32::MAX; 32];
        let mut seen_len = 0usize;
        let mut best_inside: Option<(u32, [f32; 3], f32)> = None;
        let mut best_near: Option<(u32, [f32; 3], f32)> = None;

        for dx in -radius..=radius {
            let nx = gx + dx;
            if nx < 0 || nx >= grid_side {
                continue;
            }
            for dy in -radius..=radius {
                let ny = gy + dy;
                if ny < 0 || ny >= grid_side {
                    continue;
                }
                let cell = (nx as usize) * (grid_side as usize) + (ny as usize);
                let a = self.spatial_offsets[cell] as usize;
                let b = self.spatial_offsets[cell + 1] as usize;
                for &pid in &self.spatial_polys[a..b] {
                    let mut dup = false;
                    let mut si = 0usize;
                    while si < seen_len {
                        if seen[si] == pid {
                            dup = true;
                            break;
                        }
                        si += 1;
                    }
                    if dup {
                        continue;
                    }
                    if seen_len < seen.len() {
                        seen[seen_len] = pid;
                        seen_len += 1;
                    }

                    let Ok(tag) = SurfaceTag::from_u8(self.poly_meta[pid as usize].surface_tag)
                    else {
                        continue;
                    };
                    let (raw_pt, d2_xy, inside) =
                        self.closest_point_on_poly_un_nudged(pid, pos_raw, detail);
                    let dz = (raw_pt[2] - pos_raw[2]).abs();
                    if dz > half_z {
                        continue;
                    }
                    if inside {
                        if best_inside.is_none_or(|(_, _, bd)| dz < bd)
                            && allow_poly(pid, raw_pt, tag)
                        {
                            best_inside = Some((pid, raw_pt, dz));
                        }
                    } else if best_inside.is_none() {
                        let dxy = d2_xy.sqrt();
                        if dxy <= half_xy {
                            let score = dxy + dz * 2.0;
                            if best_near.is_none_or(|(_, _, bd)| score < bd) {
                                let pt = self.nudge_inside_poly(pid, raw_pt, detail);
                                if allow_poly(pid, pt, tag) {
                                    best_near = Some((pid, pt, score));
                                }
                            }
                        }
                    }
                }
            }
        }
        best_inside
            .map(|(p, pt, _)| (p, pt))
            .or_else(|| best_near.map(|(p, pt, _)| (p, pt)))
    }

    /// Viewer helper: picks the closest polygon within `radius` UE2 units of `pos_raw`.
    #[inline]
    pub fn pick_poly_raw(&self, pos_raw: [f32; 3], radius: f32) -> Option<u32> {
        self.find_nearest_poly(pos_raw, radius.max(0.0))
    }

    /// Computes the closest interior point on polygon `pid` to `pos_raw`.
    #[inline]
    pub fn closest_point_on_poly(&self, pid: u32, pos_raw: [f32; 3]) -> [f32; 3] {
        self.closest_point_on_poly_with_detail(pid, pos_raw, None)
    }

    /// Computes the closest interior point on polygon `pid` to `pos_raw`, evaluating Z from
    /// `detail` when present.
    pub fn closest_point_on_poly_with_detail(
        &self,
        pid: u32,
        pos_raw: [f32; 3],
        detail: Option<&NavMeshDetail>,
    ) -> [f32; 3] {
        let (pt, _, inside) = self.closest_point_on_poly_un_nudged(pid, pos_raw, detail);
        if inside {
            pt
        } else {
            self.nudge_inside_poly(pid, pt, detail)
        }
    }

    fn closest_point_on_poly_un_nudged(
        &self,
        pid: u32,
        pos_raw: [f32; 3],
        detail: Option<&NavMeshDetail>,
    ) -> ([f32; 3], f32, bool) {
        if self.point_in_poly_xy(pid, pos_raw[0], pos_raw[1]) {
            return (
                [
                    pos_raw[0],
                    pos_raw[1],
                    self.poly_surface_z_at_xy(pid, pos_raw[0], pos_raw[1], detail),
                ],
                0.0,
                true,
            );
        }
        let a = self.poly_vert_offsets[pid as usize] as usize;
        let b = self.poly_vert_offsets[pid as usize + 1] as usize;
        let n = b - a;
        let mut best_pt = self.poly_centroid(pid);
        let mut best_d2 = f32::INFINITY;
        for i in 0..n {
            let p0 = self.vertex_world(self.poly_verts[a + i]);
            let p1 = self.vertex_world(self.poly_verts[a + (i + 1) % n]);
            let dx = p1[0] - p0[0];
            let dy = p1[1] - p0[1];
            let l2 = dx * dx + dy * dy;
            let t = if l2 <= 1e-8 {
                0.0
            } else {
                (((pos_raw[0] - p0[0]) * dx + (pos_raw[1] - p0[1]) * dy) / l2).clamp(0.0, 1.0)
            };
            let q = [
                p0[0] + dx * t,
                p0[1] + dy * t,
                p0[2] + (p1[2] - p0[2]) * t,
            ];
            let d2 = (q[0] - pos_raw[0]).powi(2) + (q[1] - pos_raw[1]).powi(2);
            if d2 < best_d2 {
                best_d2 = d2;
                best_pt = q;
            }
        }
        (best_pt, best_d2, false)
    }

    #[inline]
    fn nudge_inside_poly(
        &self,
        pid: u32,
        edge_pt: [f32; 3],
        detail: Option<&NavMeshDetail>,
    ) -> [f32; 3] {
        // Nudge slightly toward the centroid (capped at ~1u or 5%) so the returned point
        // sits strictly inside the polygon without jumping far inward on huge quads.
        let c = self.poly_centroid(pid);
        let dist_c = (c[0] - edge_pt[0]).hypot(c[1] - edge_pt[1]);
        let nudge = if dist_c > 1e-4 {
            (1.0 / dist_c).min(0.05)
        } else {
            0.0
        };
        let nx = edge_pt[0] + (c[0] - edge_pt[0]) * nudge;
        let ny = edge_pt[1] + (c[1] - edge_pt[1]) * nudge;
        let nz = if let Some(d) = detail
            && let Some(z) = d.sample_poly_z_at_xy(pid, nx, ny)
        {
            z
        } else {
            edge_pt[2] + (c[2] - edge_pt[2]) * nudge
        };
        [nx, ny, nz]
    }

    /// Runs generation-stamped A* (edge-midpoint cost) + SSFA funnel pathfinding into
    /// reusable `scratch` buffers (zero heap allocations in steady state).
    #[inline]
    pub fn find_path_with_scratch<FP, FE>(
        &self,
        from_raw: [f32; 3],
        to_raw: [f32; 3],
        max_nodes: usize,
        scratch: &mut QueryScratch,
        allow_poly: FP,
        allow_edge: FE,
    ) -> Option<NavPathSummary>
    where
        FP: FnMut(u32) -> bool,
        FE: FnMut([f32; 3], [f32; 3]) -> bool,
    {
        self.find_path_with_scratch_and_detail(
            from_raw,
            to_raw,
            max_nodes,
            None,
            scratch,
            allow_poly,
            allow_edge,
        )
    }

    /// Runs generation-stamped A* (edge-midpoint cost) + SSFA funnel pathfinding into
    /// reusable `scratch` buffers using `detail` for start/goal polygon matching
    /// (zero heap allocations in steady state).
    #[allow(clippy::too_many_arguments)]
    pub fn find_path_with_scratch_and_detail<FP, FE>(
        &self,
        from_raw: [f32; 3],
        to_raw: [f32; 3],
        max_nodes: usize,
        detail: Option<&NavMeshDetail>,
        scratch: &mut QueryScratch,
        mut allow_poly: FP,
        mut allow_edge: FE,
    ) -> Option<NavPathSummary>
    where
        FP: FnMut(u32) -> bool,
        FE: FnMut([f32; 3], [f32; 3]) -> bool,
    {
        if max_nodes == 0 {
            return None;
        }
        let start = self.find_nearest_poly_with_detail(from_raw, 256.0, detail)?;
        let goal = self.find_nearest_poly_with_detail(to_raw, 256.0, detail)?;
        if !allow_poly(start) || !allow_poly(goal) {
            return None;
        }

        let epoch = scratch.begin(self.poly_meta.len());
        if start == goal {
            if !allow_edge(from_raw, to_raw) {
                return None;
            }
            let len = dist3(from_raw, to_raw);
            scratch.poly_path.push(start);
            scratch.waypoints.push(from_raw);
            scratch.waypoints.push(to_raw);
            return Some(NavPathSummary {
                expanded_nodes: 1,
                raw_poly_len: len,
                smoothed_len: len,
            });
        }

        let mut expanded_nodes = 0usize;
        scratch.node_gen[start as usize] = epoch;
        scratch.g_score[start as usize] = 0.0;
        scratch.open.push(AStarNode {
            poly: start,
            f: dist3(from_raw, to_raw),
            g: 0.0,
            entry: from_raw,
        });

        let (ox, oy) = self.region_origin();
        let cs_f = f32::from(self.cs);
        let mut found = false;
        while let Some(cur) = scratch.open.pop() {
            let cur_idx = cur.poly as usize;
            let best_g = if scratch.node_gen[cur_idx] == epoch {
                scratch.g_score[cur_idx]
            } else {
                f32::INFINITY
            };
            if cur.g > best_g + 1e-4 {
                continue;
            }
            if expanded_nodes >= max_nodes {
                break;
            }
            expanded_nodes += 1;
            if cur.poly == goal {
                found = true;
                break;
            }
            let cc = self.poly_centroid(cur.poly);
            let cur_pt = if cur.poly == start { from_raw } else { cc };

            // 1. Direct shared-edge polygon neighbors using shared-edge midpoint cost.
            let a = self.poly_vert_offsets[cur_idx] as usize;
            let b = self.poly_vert_offsets[cur_idx + 1] as usize;
            let n = b - a;
            for i in 0..n {
                let nbr = self.poly_neighbors[a + i];
                if nbr == NO_POLY_NEIGHBOR || !allow_poly(nbr) {
                    continue;
                }
                let nc = self.poly_centroid(nbr);
                let nbr_pt = if nbr == goal { to_raw } else { nc };
                if !allow_edge(cur_pt, nbr_pt) {
                    continue;
                }
                let v0 = self.vertex_world(self.poly_verts[a + i]);
                let v1 = self.vertex_world(self.poly_verts[a + (i + 1) % n]);
                let mid = midpoint3(v0, v1);
                let step = dist3(cur.entry, mid);
                let (tent_g, h, next_entry) = if nbr == goal {
                    (cur.g + step + dist3(mid, to_raw), 0.0, to_raw)
                } else {
                    (cur.g + step, dist3(mid, to_raw), mid)
                };
                let nbr_idx = nbr as usize;
                let prev_g = if scratch.node_gen[nbr_idx] == epoch {
                    scratch.g_score[nbr_idx]
                } else {
                    f32::INFINITY
                };
                if tent_g + 1e-4 < prev_g {
                    scratch.node_gen[nbr_idx] = epoch;
                    scratch.g_score[nbr_idx] = tent_g;
                    scratch.came_from_poly[nbr_idx] = cur.poly;
                    scratch.came_from_portal[nbr_idx] = u32::MAX;
                    scratch.open.push(AStarNode {
                        poly: nbr,
                        f: tent_g + h,
                        g: tent_g,
                        entry: next_entry,
                    });
                }
            }

            // 2. Vertical Z-band portals & horizontal chunk-seam portals (binary search).
            if !self.portals.is_empty() {
                let mut pi = self.portals.partition_point(|p| p.from_poly < cur.poly);
                while pi < self.portals.len() && self.portals[pi].from_poly == cur.poly {
                    let p = self.portals[pi];
                    if !allow_poly(p.to_poly) {
                        pi += 1;
                        continue;
                    }
                    let anchor = [
                        ox + f32::from(p.x_cell) * cs_f,
                        oy + f32::from(p.y_cell) * cs_f,
                        f32::from(p.z_mid),
                    ];
                    let nc = self.poly_centroid(p.to_poly);
                    let nbr_pt = if p.to_poly == goal { to_raw } else { nc };
                    if !allow_edge(cur_pt, anchor) || !allow_edge(anchor, nbr_pt) {
                        pi += 1;
                        continue;
                    }
                    let step = dist3(cur.entry, anchor);
                    let (tent_g, h, next_entry) = if p.to_poly == goal {
                        (cur.g + step + dist3(anchor, to_raw), 0.0, to_raw)
                    } else {
                        (cur.g + step, dist3(anchor, to_raw), anchor)
                    };
                    let nbr_idx = p.to_poly as usize;
                    let prev_g = if scratch.node_gen[nbr_idx] == epoch {
                        scratch.g_score[nbr_idx]
                    } else {
                        f32::INFINITY
                    };
                    if tent_g + 1e-4 < prev_g {
                        scratch.node_gen[nbr_idx] = epoch;
                        scratch.g_score[nbr_idx] = tent_g;
                        scratch.came_from_poly[nbr_idx] = cur.poly;
                        scratch.came_from_portal[nbr_idx] = pi as u32;
                        scratch.open.push(AStarNode {
                            poly: p.to_poly,
                            f: tent_g + h,
                            g: tent_g,
                            entry: next_entry,
                        });
                    }
                    pi += 1;
                }
            }
        }

        if !found {
            return None;
        }

        scratch.rev_polys.push(goal);
        let mut cur = goal;
        while cur != start {
            let cur_idx = cur as usize;
            if scratch.node_gen[cur_idx] != epoch {
                return None;
            }
            let prev = scratch.came_from_poly[cur_idx];
            let p_idx = scratch.came_from_portal[cur_idx];
            scratch.rev_portals.push(p_idx);
            scratch.rev_polys.push(prev);
            cur = prev;
        }
        let rev_len = scratch.rev_polys.len();
        let mut i = rev_len;
        while i > 0 {
            i -= 1;
            scratch.poly_path.push(scratch.rev_polys[i]);
        }
        scratch.rev_portals.reverse();

        let raw_poly_len = scratch.g_score[goal as usize];
        self.funnel_smooth_into(scratch, from_raw, to_raw);
        if !scratch.waypoints.windows(2).all(|w| allow_edge(w[0], w[1])) {
            // Funnel smoothing cut across a dynamic barrier; fall back to the
            // exact A*-validated centerline/portal polyline without heap alloc.
            scratch.waypoints.clear();
            scratch.waypoints.push(from_raw);
            let poly_len = scratch.poly_path.len();
            for i in 0..poly_len - 1 {
                let p_idx = scratch.rev_portals[i];
                if p_idx != u32::MAX {
                    let p = self.portals[p_idx as usize];
                    scratch.waypoints.push([
                        ox + f32::from(p.x_cell) * cs_f,
                        oy + f32::from(p.y_cell) * cs_f,
                        f32::from(p.z_mid),
                    ]);
                }
                if i + 1 < poly_len - 1 {
                    scratch
                        .waypoints
                        .push(self.poly_centroid(scratch.poly_path[i + 1]));
                }
            }
            scratch.waypoints.push(to_raw);
            scratch.waypoints.dedup_by(|a, b| dist3(*a, *b) < 1e-3);
            if !scratch.waypoints.windows(2).all(|w| allow_edge(w[0], w[1])) {
                return None;
            }
        }
        let mut smoothed_len = 0.0f32;
        for w in scratch.waypoints.windows(2) {
            smoothed_len += dist3(w[0], w[1]);
        }

        Some(NavPathSummary {
            expanded_nodes,
            raw_poly_len,
            smoothed_len,
        })
    }

    /// Runs A* + SSFA funnel pathfinding with optional polygon and directed-edge filters and node cap.
    #[inline]
    pub fn find_path_with_filters<FP, FE>(
        &self,
        from_raw: [f32; 3],
        to_raw: [f32; 3],
        max_nodes: usize,
        allow_poly: FP,
        allow_edge: FE,
    ) -> Option<NavPathResult>
    where
        FP: FnMut(u32) -> bool,
        FE: FnMut([f32; 3], [f32; 3]) -> bool,
    {
        self.find_path_with_filters_and_detail(
            from_raw,
            to_raw,
            max_nodes,
            None,
            allow_poly,
            allow_edge,
        )
    }

    /// Runs A* + SSFA funnel pathfinding using `detail` for start/goal polygon matching.
    pub fn find_path_with_filters_and_detail<FP, FE>(
        &self,
        from_raw: [f32; 3],
        to_raw: [f32; 3],
        max_nodes: usize,
        detail: Option<&NavMeshDetail>,
        allow_poly: FP,
        allow_edge: FE,
    ) -> Option<NavPathResult>
    where
        FP: FnMut(u32) -> bool,
        FE: FnMut([f32; 3], [f32; 3]) -> bool,
    {
        let mut scratch = QueryScratch::new();
        let summary = self.find_path_with_scratch_and_detail(
            from_raw,
            to_raw,
            max_nodes,
            detail,
            &mut scratch,
            allow_poly,
            allow_edge,
        )?;
        Some(NavPathResult {
            waypoints: scratch.waypoints,
            poly_path: scratch.poly_path,
            expanded_nodes: summary.expanded_nodes,
            raw_poly_len: summary.raw_poly_len,
            smoothed_len: summary.smoothed_len,
        })
    }

    /// Runs A* + SSFA funnel pathfinding with an optional candidate polygon predicate and node cap.
    #[inline]
    pub fn find_path_with_filter<F>(
        &self,
        from_raw: [f32; 3],
        to_raw: [f32; 3],
        max_nodes: usize,
        allow_poly: F,
    ) -> Option<NavPathResult>
    where
        F: FnMut(u32) -> bool,
    {
        self.find_path_with_filters(from_raw, to_raw, max_nodes, allow_poly, |_, _| true)
    }

    /// Runs A* + SSFA funnel pathfinding with default node limit and no extra filter.
    #[inline]
    pub fn find_path(&self, from_raw: [f32; 3], to_raw: [f32; 3]) -> Option<NavPathResult> {
        self.find_path_with_filter(from_raw, to_raw, DEFAULT_MAX_ASTAR_NODES, |_| true)
    }

    /// Collects up to `max_candidates` walkable polygons near a cardinal region border
    /// (`axis = 0` for X edge, `axis = 1` for Y edge; `max_edge = false` for min edge,
    /// `true` for max edge), preferring points closest to `preferred_along` and spacing
    /// distinct samples along the border.
    pub fn collect_border_polys(
        &self,
        axis: u8,
        max_edge: bool,
        preferred_along: f32,
        max_candidates: usize,
    ) -> Vec<(u32, [f32; 3], SurfaceTag)> {
        if self.poly_meta.is_empty() || max_candidates == 0 || self.spatial_grid_side == 0 {
            return Vec::new();
        }
        let (ox, oy) = self.region_origin();
        let grid_side = self.spatial_grid_side as usize;
        let region_f = REGION_WORLD_SIZE as f32;
        let edge_idx = if max_edge { grid_side - 1 } else { 0 };
        let edge_coord = if axis == 0 {
            ox + if max_edge { region_f } else { 0.0 }
        } else {
            oy + if max_edge { region_f } else { 0.0 }
        };
        let border_margin = 256.0_f32;

        let mut seen: HashSet<u32> = HashSet::new();
        let mut raw_cands: Vec<(f32, u32, [f32; 3], SurfaceTag)> = Vec::new();
        for other in 0..grid_side {
            let (gx, gy) = if axis == 0 {
                (edge_idx, other)
            } else {
                (other, edge_idx)
            };
            let cell = gx * grid_side + gy;
            let a = self.spatial_offsets[cell] as usize;
            let b = self.spatial_offsets[cell + 1] as usize;
            for &pid in &self.spatial_polys[a..b] {
                if !seen.insert(pid) {
                    continue;
                }
                let Ok(tag) = SurfaceTag::from_u8(self.poly_meta[pid as usize].surface_tag)
                else {
                    continue;
                };
                if !tag.is_walkable() {
                    continue;
                }
                let c = self.poly_centroid(pid);
                let probe = if axis == 0 {
                    [edge_coord, c[1], c[2]]
                } else {
                    [c[0], edge_coord, c[2]]
                };
                let pt = self.closest_point_on_poly(pid, probe);
                let perp_dist = if axis == 0 {
                    (pt[0] - edge_coord).abs()
                } else {
                    (pt[1] - edge_coord).abs()
                };
                if perp_dist > border_margin {
                    continue;
                }
                let along = if axis == 0 { pt[1] } else { pt[0] };
                let score = (along - preferred_along).abs();
                raw_cands.push((score, pid, pt, tag));
            }
        }
        raw_cands.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        let mut out: Vec<(u32, [f32; 3], SurfaceTag)> = Vec::with_capacity(max_candidates);
        let mut deferred: Vec<(u32, [f32; 3], SurfaceTag)> = Vec::new();
        let min_spacing_sq = 64.0_f32 * 64.0_f32;
        for (_, pid, pt, tag) in raw_cands {
            let too_close = out.iter().any(|(_, prev, _)| {
                let da = if axis == 0 {
                    pt[1] - prev[1]
                } else {
                    pt[0] - prev[0]
                };
                da * da < min_spacing_sq
            });
            if too_close {
                if deferred.len() < max_candidates {
                    deferred.push((pid, pt, tag));
                }
                continue;
            }
            out.push((pid, pt, tag));
            if out.len() >= max_candidates {
                return out;
            }
        }
        for cand in deferred {
            if out.len() >= max_candidates {
                break;
            }
            out.push(cand);
        }
        out
    }

    /// Collects candidate polygons inside the spatial grid cells intersecting `[pos - radius, pos + radius]`.
    #[inline]
    pub fn collect_polys_in_radius(
        &self,
        pos_raw: [f32; 3],
        radius: f32,
    ) -> Vec<(u32, [f32; 3], SurfaceTag, f32)> {
        self.collect_polys_in_radius_with_detail(pos_raw, radius, None)
    }

    /// Collects candidate polygons inside the spatial grid cells intersecting `[pos - radius, pos + radius]`,
    /// evaluating returned surface Z from `detail` when present.
    pub fn collect_polys_in_radius_with_detail(
        &self,
        pos_raw: [f32; 3],
        radius: f32,
        detail: Option<&NavMeshDetail>,
    ) -> Vec<(u32, [f32; 3], SurfaceTag, f32)> {
        let mut out = Vec::new();
        if self.poly_meta.is_empty() || radius < 0.0 {
            return out;
        }
        let (ox, oy) = self.region_origin();
        let grid_side = self.spatial_grid_side as i32;
        let cell_world = REGION_WORLD_SIZE as f32 / grid_side as f32;
        let gx0 = (((pos_raw[0] - radius) - ox) / cell_world).floor() as i32;
        let gx1 = (((pos_raw[0] + radius) - ox) / cell_world).floor() as i32;
        let gy0 = (((pos_raw[1] - radius) - oy) / cell_world).floor() as i32;
        let gy1 = (((pos_raw[1] + radius) - oy) / cell_world).floor() as i32;
        let r2 = radius * radius;
        let mut seen: std::collections::HashSet<u32> = std::collections::HashSet::new();
        for nx in gx0.max(0)..=gx1.min(grid_side - 1) {
            for ny in gy0.max(0)..=gy1.min(grid_side - 1) {
                let cell = (nx as usize) * (grid_side as usize) + (ny as usize);
                let a = self.spatial_offsets[cell] as usize;
                let b = self.spatial_offsets[cell + 1] as usize;
                for &pid in &self.spatial_polys[a..b] {
                    if !seen.insert(pid) {
                        continue;
                    }
                    let Ok(tag) = SurfaceTag::from_u8(self.poly_meta[pid as usize].surface_tag)
                    else {
                        continue;
                    };
                    let pt = self.closest_point_on_poly_with_detail(pid, pos_raw, detail);
                    let dx = pt[0] - pos_raw[0];
                    let dy = pt[1] - pos_raw[1];
                    let d2 = dx * dx + dy * dy;
                    if d2 <= r2 {
                        let score = d2.sqrt() + (pt[2] - pos_raw[2]).abs() * 0.5;
                        out.push((pid, pt, tag, score));
                    }
                }
            }
        }
        out.sort_unstable_by(|a, b| a.3.total_cmp(&b.3).then_with(|| a.0.cmp(&b.0)));
        out
    }

    /// Returns `true` when `start_pid` belongs to a connected component of at least
    /// `min_polys` safe-landing polygons (`Walkable | Ramp | Bridge`) linked via
    /// shared polygon edges or portals. Stops immediately once `min_polys` is reached.
    pub fn is_in_safe_component(&self, start_pid: u32, min_polys: usize) -> bool {
        self.is_in_component_matching(start_pid, min_polys, |t| t.is_safe_landing())
    }

    /// Returns `true` when `start_pid` belongs to a connected component of at least
    /// `min_polys` walkable polygons (`Walkable | Ramp | Bridge | WaterBed`) linked via
    /// shared polygon edges or portals. Unlike [`Self::is_in_safe_component`], this accepts
    /// `WaterBed` polygons for `RDO1` `WaterJump` validation.
    pub fn is_in_walkable_component(&self, start_pid: u32, min_polys: usize) -> bool {
        self.is_in_component_matching(start_pid, min_polys, |t| t.is_walkable())
    }

    fn is_in_component_matching<F>(&self, start_pid: u32, min_polys: usize, allow: F) -> bool
    where
        F: Fn(SurfaceTag) -> bool,
    {
        let Some(start_meta) = self.poly_meta.get(start_pid as usize) else {
            return false;
        };
        let Ok(start_tag) = SurfaceTag::from_u8(start_meta.surface_tag) else {
            return false;
        };
        if !allow(start_tag) {
            return false;
        }
        if min_polys <= 1 {
            return true;
        }
        let mut visited: HashSet<u32> = HashSet::with_capacity(min_polys);
        let mut queue: VecDeque<u32> = VecDeque::with_capacity(min_polys);
        visited.insert(start_pid);
        queue.push_back(start_pid);
        while let Some(pid) = queue.pop_front() {
            for &nbr in self.poly_neighbors(pid) {
                if nbr == NO_POLY_NEIGHBOR || visited.contains(&nbr) {
                    continue;
                }
                let Some(meta) = self.poly_meta.get(nbr as usize) else {
                    continue;
                };
                if !SurfaceTag::from_u8(meta.surface_tag).is_ok_and(&allow) {
                    continue;
                }
                visited.insert(nbr);
                if visited.len() >= min_polys {
                    return true;
                }
                queue.push_back(nbr);
            }
            for portal in self.poly_portals(pid) {
                let nbr = portal.to_poly;
                if visited.contains(&nbr) {
                    continue;
                }
                let Some(meta) = self.poly_meta.get(nbr as usize) else {
                    continue;
                };
                if !SurfaceTag::from_u8(meta.surface_tag).is_ok_and(&allow) {
                    continue;
                }
                visited.insert(nbr);
                if visited.len() >= min_polys {
                    return true;
                }
                queue.push_back(nbr);
            }
        }
        false
    }

    fn funnel_smooth_into(
        &self,
        scratch: &mut QueryScratch,
        start_pt: [f32; 3],
        goal_pt: [f32; 3],
    ) {
        let (ox, oy) = self.region_origin();
        let cs_f = f32::from(self.cs);
        scratch.funnel_segs.clear();
        let poly_len = scratch.poly_path.len();
        for i in 0..poly_len - 1 {
            let pa = scratch.poly_path[i];
            let pb = scratch.poly_path[i + 1];
            let ca = self.poly_centroid(pa);
            let cb = self.poly_centroid(pb);
            let p_idx = scratch.rev_portals[i];
            if p_idx != u32::MAX {
                let p = self.portals[p_idx as usize];
                let anchor = [
                    ox + f32::from(p.x_cell) * cs_f,
                    oy + f32::from(p.y_cell) * cs_f,
                    f32::from(p.z_mid),
                ];
                let is_vert = (p.flags & PORTAL_FLAG_VERTICAL) != 0;
                if is_vert {
                    scratch.funnel_segs.push((anchor, anchor, true));
                } else if let Some((p0, p1)) = self.find_seam_overlap_segment(pa, pb, p) {
                    let (left, right) = if triarea2(ca, cb, p0) >= triarea2(ca, cb, p1) {
                        (p0, p1)
                    } else {
                        (p1, p0)
                    };
                    scratch.funnel_segs.push((left, right, false));
                } else {
                    scratch.funnel_segs.push((anchor, anchor, false));
                }
            } else if let Some((v0, v1)) = self.find_shared_edge(pa, pb) {
                let p0 = self.vertex_world(v0);
                let p1 = self.vertex_world(v1);
                let (left, right) = if triarea2(ca, cb, p0) >= triarea2(ca, cb, p1) {
                    (p0, p1)
                } else {
                    (p1, p0)
                };
                scratch.funnel_segs.push((left, right, false));
            } else {
                let mid = midpoint3(ca, cb);
                scratch.funnel_segs.push((mid, mid, false));
            }
        }

        scratch.waypoints.clear();
        scratch.waypoints.push(start_pt);
        let mut cur_start = start_pt;
        let mut seg_begin = 0usize;
        let segs_len = scratch.funnel_segs.len();
        for i in 0..=segs_len {
            let at_end = i == segs_len;
            let is_pin = !at_end && scratch.funnel_segs[i].2;
            if !at_end && !is_pin {
                continue;
            }
            let cur_goal = if at_end {
                goal_pt
            } else {
                scratch.funnel_segs[i].0
            };
            let slice = &scratch.funnel_segs[seg_begin..i];
            ssfa_pull_into(
                slice,
                cur_start,
                cur_goal,
                &mut scratch.ssfa_portals,
                &mut scratch.waypoints,
            );
            cur_start = cur_goal;
            seg_begin = i + 1;
        }
        scratch.waypoints.dedup_by(|a, b| dist3(*a, *b) < 1e-3);
    }

    fn find_shared_edge(&self, pa: u32, pb: u32) -> Option<(u32, u32)> {
        let a = self.poly_vert_offsets[pa as usize] as usize;
        let b = self.poly_vert_offsets[pa as usize + 1] as usize;
        let n = b - a;
        for i in 0..n {
            if self.poly_neighbors[a + i] == pb {
                let v0 = self.poly_verts[a + i];
                let v1 = self.poly_verts[a + (i + 1) % n];
                return Some((v0, v1));
            }
        }
        None
    }

    fn find_seam_overlap_segment(
        &self,
        pa: u32,
        pb: u32,
        portal: NavPortal,
    ) -> Option<([f32; 3], [f32; 3])> {
        let (ox, oy) = self.region_origin();
        let cs_f = f32::from(self.cs);
        let z = f32::from(portal.z_mid);
        let find_axis_interval =
            |pid: u32, is_x: bool, seam_c: u16, anchor_t: u16| -> Option<(u16, u16)> {
                let a = self.poly_vert_offsets[pid as usize] as usize;
                let b = self.poly_vert_offsets[pid as usize + 1] as usize;
                let n = b - a;
                for i in 0..n {
                    let v0 = self.vertices[self.poly_verts[a + i] as usize];
                    let v1 = self.vertices[self.poly_verts[a + (i + 1) % n] as usize];
                    let (c0, c1, t0, t1) = if is_x {
                        (v0.x_cell, v1.x_cell, v0.y_cell, v1.y_cell)
                    } else {
                        (v0.y_cell, v1.y_cell, v0.x_cell, v1.x_cell)
                    };
                    if c0 == seam_c && c1 == seam_c {
                        let lo = t0.min(t1);
                        let hi = t0.max(t1);
                        if hi > lo && anchor_t >= lo && anchor_t <= hi {
                            return Some((lo, hi));
                        }
                    }
                }
                None
            };

        for is_x in [true, false] {
            let (seam_c, anchor_t) = if is_x {
                (portal.x_cell, portal.y_cell)
            } else {
                (portal.y_cell, portal.x_cell)
            };
            if let (Some((a0, a1)), Some((b0, b1))) = (
                find_axis_interval(pa, is_x, seam_c, anchor_t),
                find_axis_interval(pb, is_x, seam_c, anchor_t),
            ) {
                let ov0 = a0.max(b0);
                let ov1 = a1.min(b1);
                if ov1 > ov0 {
                    let (p0, p1) = if is_x {
                        (
                            [ox + f32::from(seam_c) * cs_f, oy + f32::from(ov0) * cs_f, z],
                            [ox + f32::from(seam_c) * cs_f, oy + f32::from(ov1) * cs_f, z],
                        )
                    } else {
                        (
                            [ox + f32::from(ov0) * cs_f, oy + f32::from(seam_c) * cs_f, z],
                            [ox + f32::from(ov1) * cs_f, oy + f32::from(seam_c) * cs_f, z],
                        )
                    };
                    return Some((p0, p1));
                }
            }
        }
        None
    }
}

/// Simple Stupid Funnel Algorithm reusing `portals_scratch` for zero steady-state
/// heap allocations (UE2 right-handed XY winding: `left = CCW+`, `right = CW-`).
pub fn ssfa_pull_into(
    portals_in: &[([f32; 3], [f32; 3], bool)],
    start_pt: [f32; 3],
    goal_pt: [f32; 3],
    portals_scratch: &mut Vec<([f32; 3], [f32; 3])>,
    out: &mut Vec<[f32; 3]>,
) {
    if portals_in.is_empty() {
        out.push(goal_pt);
        return;
    }
    portals_scratch.clear();
    for &(l, r, _) in portals_in {
        portals_scratch.push((l, r));
    }
    portals_scratch.push((goal_pt, goal_pt));

    let mut apex = start_pt;
    let mut left = start_pt;
    let mut right = start_pt;
    let mut left_i = 0usize;
    let mut right_i = 0usize;

    let mut i = 0usize;
    while i < portals_scratch.len() {
        let (p_left, p_right) = portals_scratch[i];

        // Update right vertex (in UE2 XY plane, left is CCW+ and right is CW-).
        if triarea2(apex, right, p_right) >= 0.0 {
            if eq2(apex, right) || triarea2(apex, left, p_right) < 0.0 {
                right = p_right;
                right_i = i;
            } else {
                out.push(left);
                apex = left;
                let apex_i = left_i;
                left = apex;
                right = apex;
                left_i = apex_i;
                right_i = apex_i;
                i = apex_i + 1;
                continue;
            }
        }

        // Update left vertex (in UE2 XY plane, left is CCW+ and right is CW-).
        if triarea2(apex, left, p_left) <= 0.0 {
            if eq2(apex, left) || triarea2(apex, right, p_left) > 0.0 {
                left = p_left;
                left_i = i;
            } else {
                out.push(right);
                apex = right;
                let apex_i = right_i;
                left = apex;
                right = apex;
                left_i = apex_i;
                right_i = apex_i;
                i = apex_i + 1;
                continue;
            }
        }
        i += 1;
    }
    out.push(goal_pt);
}

/// Simple Stupid Funnel Algorithm using UE2 right-handed XY winding (`left = CCW+`, `right = CW-`).
pub fn ssfa_pull(
    portals_in: &[([f32; 3], [f32; 3], bool)],
    start_pt: [f32; 3],
    goal_pt: [f32; 3],
    out: &mut Vec<[f32; 3]>,
) {
    let mut scratch = Vec::with_capacity(portals_in.len() + 1);
    ssfa_pull_into(portals_in, start_pt, goal_pt, &mut scratch, out);
}

#[inline]
fn midpoint3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5, (a[2] + b[2]) * 0.5]
}

#[inline]
pub fn triarea2(a: [f32; 3], b: [f32; 3], c: [f32; 3]) -> f32 {
    (b[0] - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (b[1] - a[1])
}

#[inline]
fn eq2(a: [f32; 3], b: [f32; 3]) -> bool {
    (a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) < 1e-4
}

#[inline]
pub fn dist3(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

#[derive(Clone, Copy, Debug)]
struct AStarNode {
    poly: u32,
    f: f32,
    g: f32,
    entry: [f32; 3],
}

impl PartialEq for AStarNode {
    fn eq(&self, other: &Self) -> bool {
        self.f.to_bits() == other.f.to_bits() && self.poly == other.poly
    }
}
impl Eq for AStarNode {}
impl PartialOrd for AStarNode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for AStarNode {
    fn cmp(&self, other: &Self) -> Ordering {
        other.f.total_cmp(&self.f).then_with(|| other.poly.cmp(&self.poly))
    }
}
