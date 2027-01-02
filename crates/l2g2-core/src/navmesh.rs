//! Zero-dependency pure-safe-Rust runtime representation, `RNM1` codec,
//! inspection helpers, and A* + SSFA funnel pathfinding over `L2G2` Section `0x0003` (`NAVMESH`).

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};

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

/// Sentinel indicating a polygon edge is a solid wall or unlinked chunk boundary.
pub const NO_POLY_NEIGHBOR: u32 = u32::MAX;
/// Portal flag bit: connects polygons across adjacent overlapping vertical Z-bands.
pub const PORTAL_FLAG_VERTICAL: u16 = 1 << 0;
/// Portal flag bit: connects polygons across a horizontal chunk seam.
pub const PORTAL_FLAG_SEAM: u16 = 1 << 1;

/// Default maximum A* nodes expanded when callers do not pass a custom cap.
pub const DEFAULT_MAX_ASTAR_NODES: usize = 16_384;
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
        for _ in 0..poly_count {
            let raw_tag = bytes[off];
            // Strict canonical range check (`0..=5`).
            let _ = SurfaceTag::from_u8(raw_tag)?;
            poly_meta.push(PolyMeta {
                surface_tag: raw_tag,
                flags: bytes[off + 1],
                band_id: read_u16(bytes, off + 2)?,
            });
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
    pub fn find_poly_containing_xy_near_z(&self, pos_raw: [f32; 3], z_tol: f32) -> Option<u32> {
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
                let pz = self.poly_z_at_xy(pid, pos_raw[0], pos_raw[1]);
                let dz = (pz - pos_raw[2]).abs();
                if dz <= z_tol && best.is_none_or(|(_, bd)| dz < bd) {
                    best = Some((pid, dz));
                }
            }
        }
        best.map(|(p, _)| p)
    }

    /// Finds the nearest polygon containing (or within `max_snap_xy`) world point `pos_raw`.
    pub fn find_nearest_poly(&self, pos_raw: [f32; 3], max_snap_xy: f32) -> Option<u32> {
        if self.poly_meta.is_empty() {
            return None;
        }
        let (ox, oy) = self.region_origin();
        let grid_side = self.spatial_grid_side as i32;
        let cell_world = REGION_WORLD_SIZE as f32 / grid_side as f32;
        let gx = ((pos_raw[0] - ox) / cell_world).floor() as i32;
        let gy = ((pos_raw[1] - oy) / cell_world).floor() as i32;
        let radius = ((max_snap_xy / cell_world).ceil() as i32).clamp(0, 8);

        let mut best_inside: Option<(u32, f32)> = None;
        let mut best_near: Option<(u32, f32)> = None;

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
                    if self.point_in_poly_xy(pid, pos_raw[0], pos_raw[1]) {
                        let pz = self.poly_z_at_xy(pid, pos_raw[0], pos_raw[1]);
                        let dz = (pz - pos_raw[2]).abs();
                        if best_inside.is_none_or(|(_, bd)| dz < bd) {
                            best_inside = Some((pid, dz));
                        }
                    } else if best_inside.is_none() {
                        let c = self.poly_centroid(pid);
                        let dxy = (c[0] - pos_raw[0]).hypot(c[1] - pos_raw[1]);
                        if dxy <= max_snap_xy {
                            let score = dxy + (c[2] - pos_raw[2]).abs() * 2.0;
                            if best_near.is_none_or(|(_, bd)| score < bd) {
                                best_near = Some((pid, score));
                            }
                        }
                    }
                }
            }
        }
        best_inside.or(best_near).map(|(p, _)| p)
    }

    /// Viewer helper: picks the closest polygon within `radius` UE2 units of `pos_raw`.
    #[inline]
    pub fn pick_poly_raw(&self, pos_raw: [f32; 3], radius: f32) -> Option<u32> {
        self.find_nearest_poly(pos_raw, radius.max(0.0))
    }

    /// Computes the closest interior point on polygon `pid` to `pos_raw`.
    pub fn closest_point_on_poly(&self, pid: u32, pos_raw: [f32; 3]) -> [f32; 3] {
        if self.point_in_poly_xy(pid, pos_raw[0], pos_raw[1]) {
            return [
                pos_raw[0],
                pos_raw[1],
                self.poly_z_at_xy(pid, pos_raw[0], pos_raw[1]),
            ];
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
        // Nudge slightly toward the centroid so the returned point sits strictly inside the polygon.
        let c = self.poly_centroid(pid);
        [
            best_pt[0] + (c[0] - best_pt[0]) * 0.05,
            best_pt[1] + (c[1] - best_pt[1]) * 0.05,
            best_pt[2] + (c[2] - best_pt[2]) * 0.05,
        ]
    }

    /// Runs A* + SSFA funnel pathfinding with optional polygon and directed-edge filters and node cap.
    pub fn find_path_with_filters<FP, FE>(
        &self,
        from_raw: [f32; 3],
        to_raw: [f32; 3],
        max_nodes: usize,
        mut allow_poly: FP,
        mut allow_edge: FE,
    ) -> Option<NavPathResult>
    where
        FP: FnMut(u32) -> bool,
        FE: FnMut([f32; 3], [f32; 3]) -> bool,
    {
        if max_nodes == 0 {
            return None;
        }
        let start = self.find_nearest_poly(from_raw, 256.0)?;
        let goal = self.find_nearest_poly(to_raw, 256.0)?;
        if !allow_poly(start) || !allow_poly(goal) {
            return None;
        }

        if start == goal {
            if !allow_edge(from_raw, to_raw) {
                return None;
            }
            let len = dist3(from_raw, to_raw);
            return Some(NavPathResult {
                waypoints: vec![from_raw, to_raw],
                poly_path: vec![start],
                expanded_nodes: 1,
                raw_poly_len: len,
                smoothed_len: len,
            });
        }

        let goal_c = self.poly_centroid(goal);
        let mut g_score: HashMap<u32, f32> = HashMap::new();
        let mut came_from: HashMap<u32, (u32, Option<usize>)> = HashMap::new();
        let mut heap: BinaryHeap<AStarNode> = BinaryHeap::new();
        let mut expanded_nodes = 0usize;

        g_score.insert(start, 0.0);
        heap.push(AStarNode {
            poly: start,
            f: dist3(self.poly_centroid(start), goal_c),
            g: 0.0,
        });

        let (ox, oy) = self.region_origin();
        let cs_f = f32::from(self.cs);
        let mut found = false;
        while let Some(cur) = heap.pop() {
            if cur.g > *g_score.get(&cur.poly).unwrap_or(&f32::INFINITY) + 1e-4 {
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

            // 1. Direct shared-edge polygon neighbors.
            let a = self.poly_vert_offsets[cur.poly as usize] as usize;
            let b = self.poly_vert_offsets[cur.poly as usize + 1] as usize;
            for &nbr in &self.poly_neighbors[a..b] {
                if nbr == NO_POLY_NEIGHBOR || !allow_poly(nbr) {
                    continue;
                }
                let nc = self.poly_centroid(nbr);
                let nbr_pt = if nbr == goal { to_raw } else { nc };
                if !allow_edge(cur_pt, nbr_pt) {
                    continue;
                }
                let tent_g = cur.g + dist3(cc, nc);
                if tent_g + 1e-4 < *g_score.get(&nbr).unwrap_or(&f32::INFINITY) {
                    g_score.insert(nbr, tent_g);
                    came_from.insert(nbr, (cur.poly, None));
                    heap.push(AStarNode {
                        poly: nbr,
                        f: tent_g + dist3(nc, goal_c),
                        g: tent_g,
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
                    let tent_g = cur.g + dist3(cc, anchor) + dist3(anchor, nc);
                    if tent_g + 1e-4 < *g_score.get(&p.to_poly).unwrap_or(&f32::INFINITY) {
                        g_score.insert(p.to_poly, tent_g);
                        came_from.insert(p.to_poly, (cur.poly, Some(pi)));
                        heap.push(AStarNode {
                            poly: p.to_poly,
                            f: tent_g + dist3(nc, goal_c),
                            g: tent_g,
                        });
                    }
                    pi += 1;
                }
            }
        }

        if !found {
            return None;
        }

        let mut rev_polys = vec![goal];
        let mut rev_portals: Vec<Option<usize>> = Vec::new();
        let mut cur = goal;
        while cur != start {
            let &(prev, p_opt) = came_from.get(&cur)?;
            rev_portals.push(p_opt);
            rev_polys.push(prev);
            cur = prev;
        }
        rev_polys.reverse();
        rev_portals.reverse();

        let mut raw_poly_len = 0.0f32;
        let mut prev_pt = from_raw;
        for &pid in &rev_polys[1..rev_polys.len() - 1] {
            let c = self.poly_centroid(pid);
            raw_poly_len += dist3(prev_pt, c);
            prev_pt = c;
        }
        raw_poly_len += dist3(prev_pt, to_raw);

        let mut waypoints = self.funnel_smooth(&rev_polys, &rev_portals, from_raw, to_raw);
        if !waypoints.windows(2).all(|w| allow_edge(w[0], w[1])) {
            // Funnel smoothing cut across a dynamic barrier; fall back to the
            // exact A*-validated centerline/portal polyline.
            let mut safe_pts = Vec::with_capacity(rev_polys.len() + rev_portals.len());
            safe_pts.push(from_raw);
            for i in 0..rev_polys.len() - 1 {
                if let Some(pi) = rev_portals[i] {
                    let p = self.portals[pi];
                    safe_pts.push([
                        ox + f32::from(p.x_cell) * cs_f,
                        oy + f32::from(p.y_cell) * cs_f,
                        f32::from(p.z_mid),
                    ]);
                }
                if i + 1 < rev_polys.len() - 1 {
                    safe_pts.push(self.poly_centroid(rev_polys[i + 1]));
                }
            }
            safe_pts.push(to_raw);
            safe_pts.dedup_by(|a, b| dist3(*a, *b) < 1e-3);
            if !safe_pts.windows(2).all(|w| allow_edge(w[0], w[1])) {
                return None;
            }
            waypoints = safe_pts;
        }
        let mut smoothed_len = 0.0f32;
        for w in waypoints.windows(2) {
            smoothed_len += dist3(w[0], w[1]);
        }

        Some(NavPathResult {
            waypoints,
            poly_path: rev_polys,
            expanded_nodes,
            raw_poly_len,
            smoothed_len,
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
    pub fn collect_polys_in_radius(&self, pos_raw: [f32; 3], radius: f32) -> Vec<(u32, [f32; 3], SurfaceTag, f32)> {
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
                    let pt = self.closest_point_on_poly(pid, pos_raw);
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
        let Some(start_meta) = self.poly_meta.get(start_pid as usize) else {
            return false;
        };
        let Ok(start_tag) = SurfaceTag::from_u8(start_meta.surface_tag) else {
            return false;
        };
        if !start_tag.is_safe_landing() {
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
                if !SurfaceTag::from_u8(meta.surface_tag)
                    .is_ok_and(|t| t.is_safe_landing())
                {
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
                if !SurfaceTag::from_u8(meta.surface_tag)
                    .is_ok_and(|t| t.is_safe_landing())
                {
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

    fn funnel_smooth(
        &self,
        poly_path: &[u32],
        portals_between: &[Option<usize>],
        start_pt: [f32; 3],
        goal_pt: [f32; 3],
    ) -> Vec<[f32; 3]> {
        let (ox, oy) = self.region_origin();
        let cs_f = f32::from(self.cs);
        let mut segs: Vec<([f32; 3], [f32; 3], bool)> = Vec::with_capacity(poly_path.len() + 1);
        for i in 0..poly_path.len() - 1 {
            let pa = poly_path[i];
            let pb = poly_path[i + 1];
            let ca = self.poly_centroid(pa);
            let cb = self.poly_centroid(pb);
            if let Some(pi) = portals_between[i] {
                let p = self.portals[pi];
                let anchor = [
                    ox + f32::from(p.x_cell) * cs_f,
                    oy + f32::from(p.y_cell) * cs_f,
                    f32::from(p.z_mid),
                ];
                let is_vert = (p.flags & PORTAL_FLAG_VERTICAL) != 0;
                if is_vert {
                    segs.push((anchor, anchor, true));
                } else if let Some((p0, p1)) = self.find_seam_overlap_segment(pa, pb, p) {
                    let (left, right) = if triarea2(ca, cb, p0) >= triarea2(ca, cb, p1) {
                        (p0, p1)
                    } else {
                        (p1, p0)
                    };
                    segs.push((left, right, false));
                } else {
                    segs.push((anchor, anchor, false));
                }
            } else if let Some((v0, v1)) = self.find_shared_edge(pa, pb) {
                let p0 = self.vertex_world(v0);
                let p1 = self.vertex_world(v1);
                let (left, right) = if triarea2(ca, cb, p0) >= triarea2(ca, cb, p1) {
                    (p0, p1)
                } else {
                    (p1, p0)
                };
                segs.push((left, right, false));
            } else {
                let mid = [
                    (ca[0] + cb[0]) * 0.5,
                    (ca[1] + cb[1]) * 0.5,
                    (ca[2] + cb[2]) * 0.5,
                ];
                segs.push((mid, mid, false));
            }
        }

        let mut out = vec![start_pt];
        let mut cur_start = start_pt;
        let mut seg_begin = 0usize;
        for i in 0..=segs.len() {
            let at_end = i == segs.len();
            let is_pin = !at_end && segs[i].2;
            if !at_end && !is_pin {
                continue;
            }
            let cur_goal = if at_end { goal_pt } else { segs[i].0 };
            let slice = &segs[seg_begin..i];
            ssfa_pull(slice, cur_start, cur_goal, &mut out);
            cur_start = cur_goal;
            seg_begin = i + 1;
        }
        out.dedup_by(|a, b| dist3(*a, *b) < 1e-3);
        out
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

/// Simple Stupid Funnel Algorithm using UE2 right-handed XY winding (`left = CCW+`, `right = CW-`).
pub fn ssfa_pull(
    portals_in: &[([f32; 3], [f32; 3], bool)],
    start_pt: [f32; 3],
    goal_pt: [f32; 3],
    out: &mut Vec<[f32; 3]>,
) {
    if portals_in.is_empty() {
        out.push(goal_pt);
        return;
    }
    let mut portals: Vec<([f32; 3], [f32; 3])> = Vec::with_capacity(portals_in.len() + 1);
    for &(l, r, _) in portals_in {
        portals.push((l, r));
    }
    portals.push((goal_pt, goal_pt));

    let mut apex = start_pt;
    let mut left = start_pt;
    let mut right = start_pt;
    let mut left_i = 0usize;
    let mut right_i = 0usize;

    let mut i = 0usize;
    while i < portals.len() {
        let (p_left, p_right) = portals[i];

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

struct AStarNode {
    poly: u32,
    f: f32,
    g: f32,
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
