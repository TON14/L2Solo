//! Pure-safe-Rust runtime representation, codec, and zero-allocation traversal
//! for `L2G2` v1.0 Section `0x0002` (`STATIC_LOS_BVH`).

use crate::error::{L2g2Error, Result};
use crate::types::{RayHit, read_f32, read_u16, read_u32};

/// Fixed v1.0 subheader size for section `0x0002 STATIC_LOS_BVH`.
pub const BVH_SUBHEADER_LEN: usize = 48;
/// Stack capacity for zero-allocation BVH2 traversal.
pub const TRAVERSAL_STACK_LEN: usize = 64;

/// `STATIC_LOS_BVH` v1.0 subheader flag bits.
pub const BVH_FLAG_VERT_TILE_LOCAL_U16: u32 = 1 << 0;
pub const BVH_FLAG_VERT_F32: u32 = 1 << 1;
pub const BVH_FLAG_NODE_F32: u32 = 1 << 2;
pub const BVH_FLAG_HAS_TRI_META: u32 = 1 << 3;
pub const BVH_KNOWN_FLAGS: u32 =
    BVH_FLAG_VERT_TILE_LOCAL_U16 | BVH_FLAG_VERT_F32 | BVH_FLAG_NODE_F32 | BVH_FLAG_HAS_TRI_META;

/// Canonical per-triangle `u8` metadata bitflags stored in `BvhData.tri_meta`
/// when `BVH_FLAG_HAS_TRI_META` (`0x0008`) is set.
pub const TRI_META_ALPHA_CUTOUT: u8 = 1 << 0;
pub const TRI_META_TRANSLUCENT_FX: u8 = 1 << 1;
pub const TRI_META_TWO_SIDED: u8 = 1 << 2;
pub const TRI_META_TREE_TRUNK: u8 = 1 << 3;
pub const TRI_META_NON_SOLID_FOLIAGE_OR_CLOTH: u8 = 1 << 4;
pub const TRI_META_OPAQUE_SOLID: u8 = 1 << 5;
pub const TRI_META_KNOWN_MASK: u8 = TRI_META_ALPHA_CUTOUT
    | TRI_META_TRANSLUCENT_FX
    | TRI_META_TWO_SIDED
    | TRI_META_TREE_TRUNK
    | TRI_META_NON_SOLID_FOLIAGE_OR_CLOTH
    | TRI_META_OPAQUE_SOLID;

/// Strict per-axis L-infinity quantization error ceiling for v1.0 (UE2 units).
pub const MAX_QUANT_ERR_LIMIT_UE2: f32 = 0.5;

/// Result of a swept-sphere collision cast in `STATIC_LOS_BVH`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SphereHit {
    pub t: f32,
    pub center: [f32; 3],
    pub contact: [f32; 3],
    pub normal: [f32; 3],
    pub tri_index: u32,
    pub initial_overlap: bool,
}

/// Vertex storage mode for [`BvhData`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BvhVertexMode {
    /// Region-global `[u16; 3]` quantized against `[aabb_min, aabb_max]`.
    GlobalU16,
    /// Per-chunk local `[u16; 3]` with exact `0.5u` step (max L∞ err `<= 0.25u`).
    TileLocalU16,
    /// Unquantized world-space `[f32; 3]` fallback (`0.0u` err).
    F32,
}

impl BvhVertexMode {
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GlobalU16 => "global_u16",
            Self::TileLocalU16 => "tile_local_u16",
            Self::F32 => "f32",
        }
    }
}

/// Vertex backing store for `STATIC_LOS_BVH` v1.0.
#[derive(Clone, Debug)]
pub enum BvhVertices {
    GlobalU16(Vec<[u16; 3]>),
    TileLocalU16 {
        local_scale: f32,
        chunk_origins: Vec<[f32; 3]>,
        chunk_vert_starts: Vec<u32>,
        vertices: Vec<[u16; 3]>,
    },
    F32(Vec<[f32; 3]>),
}

impl BvhVertices {
    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::GlobalU16(v) => v.len(),
            Self::TileLocalU16 { vertices, .. } => vertices.len(),
            Self::F32(v) => v.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub const fn mode(&self) -> BvhVertexMode {
        match self {
            Self::GlobalU16(_) => BvhVertexMode::GlobalU16,
            Self::TileLocalU16 { .. } => BvhVertexMode::TileLocalU16,
            Self::F32(_) => BvhVertexMode::F32,
        }
    }

    #[inline]
    pub fn heap_bytes(&self) -> usize {
        match self {
            Self::GlobalU16(v) => v.len() * std::mem::size_of::<[u16; 3]>(),
            Self::TileLocalU16 {
                chunk_origins,
                chunk_vert_starts,
                vertices,
                ..
            } => {
                chunk_origins.len() * std::mem::size_of::<[f32; 3]>()
                    + chunk_vert_starts.len() * std::mem::size_of::<u32>()
                    + vertices.len() * std::mem::size_of::<[u16; 3]>()
            }
            Self::F32(v) => v.len() * std::mem::size_of::<[f32; 3]>(),
        }
    }

    #[inline]
    pub fn serialized_bytes(&self) -> usize {
        match self {
            Self::GlobalU16(v) => v.len() * 6,
            Self::TileLocalU16 {
                chunk_origins,
                vertices,
                ..
            } => 8 + chunk_origins.len() * 16 + vertices.len() * 6,
            Self::F32(v) => v.len() * 12,
        }
    }

    pub fn shrink_to_fit(&mut self) {
        match self {
            Self::GlobalU16(v) => v.shrink_to_fit(),
            Self::TileLocalU16 {
                chunk_origins,
                chunk_vert_starts,
                vertices,
                ..
            } => {
                chunk_origins.shrink_to_fit();
                chunk_vert_starts.shrink_to_fit();
                vertices.shrink_to_fit();
            }
            Self::F32(v) => v.shrink_to_fit(),
        }
    }
}

/// 32-byte flat BVH2 node with `f32` AABB bounds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BvhNodeF32 {
    pub min: [f32; 3],
    pub max: [f32; 3],
    pub first_or_right: u32,
    pub count: u32,
}

/// 20-byte compact flat BVH2 node with region-quantized `u16` AABB bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BvhNodeU16 {
    pub min: [u16; 3],
    pub max: [u16; 3],
    pub first_or_right: u32,
    pub count: u32,
}

/// Flat BVH2 node backing store (`20 B` `U16` default, opt-in `32 B` `F32`).
#[derive(Clone, Debug)]
pub enum BvhNodes {
    U16(Vec<BvhNodeU16>),
    F32(Vec<BvhNodeF32>),
}

impl BvhNodes {
    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::U16(n) => n.len(),
            Self::F32(n) => n.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::U16(_) => "u16",
            Self::F32(_) => "f32",
        }
    }

    #[inline]
    pub fn heap_bytes(&self) -> usize {
        match self {
            Self::U16(n) => n.len() * std::mem::size_of::<BvhNodeU16>(),
            Self::F32(n) => n.len() * std::mem::size_of::<BvhNodeF32>(),
        }
    }

    #[inline]
    pub fn serialized_bytes(&self) -> usize {
        match self {
            Self::U16(n) => n.len() * 20,
            Self::F32(n) => n.len() * 32,
        }
    }

    pub fn shrink_to_fit(&mut self) {
        match self {
            Self::U16(n) => n.shrink_to_fit(),
            Self::F32(n) => n.shrink_to_fit(),
        }
    }
}

/// Read-only summary statistics for viewer/diagnostic inspection of [`BvhData`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BvhStats {
    pub vertex_mode: BvhVertexMode,
    pub node_mode: &'static str,
    pub node_count: usize,
    pub tri_count: usize,
    pub vert_count: usize,
    pub max_quant_err_u: f32,
    pub max_depth: usize,
    pub aabb_min: [f32; 3],
    pub aabb_max: [f32; 3],
}

/// Runtime `STATIC_LOS_BVH` v1.0 flat BVH2 (`global_u16`, `tile_local_u16`, or `f32` vertices;
/// `20 B` `BvhNodeU16` default or `32 B` `BvhNodeF32`).
#[derive(Clone, Debug)]
pub struct BvhData {
    pub origin_min: [f32; 3],
    pub aabb_max: [f32; 3],
    pub scale: [f32; 3],
    pub inv_scale: [f32; 3],
    pub max_quant_error_ue2: f32,
    pub max_depth: usize,
    pub nodes: BvhNodes,
    pub vertices: BvhVertices,
    pub indices: Vec<[u32; 3]>,
    pub tri_meta: Option<Vec<u8>>,
    pub raw_vertex_count: usize,
}

impl BvhData {
    #[inline]
    pub fn compute_region_scaling(origin_min: [f32; 3], aabb_max: [f32; 3]) -> ([f32; 3], [f32; 3]) {
        let mut scale = [0.0f32; 3];
        let mut inv_scale = [0.0f32; 3];
        for a in 0..3 {
            let extent = (aabb_max[a] - origin_min[a]).max(1.0);
            scale[a] = extent / 65535.0;
            inv_scale[a] = 65535.0 / extent;
        }
        (scale, inv_scale)
    }

    #[inline]
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    #[inline]
    pub fn tri_count(&self) -> usize {
        self.indices.len()
    }

    #[inline]
    pub fn vert_count(&self) -> usize {
        self.vertices.len()
    }

    #[inline]
    pub fn vertex_mode(&self) -> &'static str {
        self.vertices.mode().as_str()
    }

    #[inline]
    pub fn node_mode(&self) -> &'static str {
        self.nodes.as_str()
    }

    #[inline]
    pub fn max_quant_err_u(&self) -> f32 {
        self.max_quant_error_ue2
    }

    #[inline]
    pub fn stats(&self) -> BvhStats {
        BvhStats {
            vertex_mode: self.vertices.mode(),
            node_mode: self.nodes.as_str(),
            node_count: self.nodes.len(),
            tri_count: self.indices.len(),
            vert_count: self.vertices.len(),
            max_quant_err_u: self.max_quant_error_ue2,
            max_depth: self.max_depth,
            aabb_min: self.origin_min,
            aabb_max: self.aabb_max,
        }
    }

    #[inline]
    pub fn ram_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.nodes.heap_bytes()
            + self.vertices.heap_bytes()
            + self.indices.len() * std::mem::size_of::<[u32; 3]>()
            + self.tri_meta.as_ref().map_or(0, Vec::len)
    }

    #[inline]
    pub fn serialized_bytes(&self) -> usize {
        BVH_SUBHEADER_LEN
            + self.vertices.serialized_bytes()
            + self.indices.len() * 12
            + self.tri_meta.as_ref().map_or(0, Vec::len)
            + self.nodes.serialized_bytes()
    }

    #[inline]
    pub fn dequant_global(&self, q: [u16; 3]) -> [f32; 3] {
        [
            self.origin_min[0] + f32::from(q[0]) * self.scale[0],
            self.origin_min[1] + f32::from(q[1]) * self.scale[1],
            self.origin_min[2] + f32::from(q[2]) * self.scale[2],
        ]
    }

    #[inline]
    pub fn dequant_vertex(&self, vi: u32) -> [f32; 3] {
        dequant_from_store(&self.vertices, vi, self.origin_min, self.scale)
    }

    /// Zero-allocation nearest-hit raycast along a unit direction (`[u32; 64]` stack).
    #[inline]
    pub fn raycast(
        &self,
        origin: [f32; 3],
        dir: [f32; 3],
        t_min: f32,
        t_max: f32,
    ) -> Option<RayHit> {
        if self.nodes.is_empty() {
            return None;
        }
        if let (BvhNodes::U16(nodes), BvhVertices::GlobalU16(vertices)) =
            (&self.nodes, &self.vertices)
        {
            return self.raycast_global_u16_fast(nodes, vertices, origin, dir, t_min, t_max);
        }
        self.raycast_general(origin, dir, t_min, t_max)
    }

    /// Zero-allocation nearest-hit segment raycast from `from_raw` to `to_raw`.
    #[inline]
    pub fn raycast_segment(&self, from_raw: [f32; 3], to_raw: [f32; 3]) -> Option<RayHit> {
        let d = sub3(to_raw, from_raw);
        let len = dot3(d, d).sqrt();
        if !len.is_finite() || len <= 1e-5 {
            return None;
        }
        let dir = mul3(d, len.recip());
        self.raycast(from_raw, dir, 0.0, len)
    }

    #[inline]
    fn raycast_global_u16_fast(
        &self,
        nodes: &[BvhNodeU16],
        vertices: &[[u16; 3]],
        origin: [f32; 3],
        dir: [f32; 3],
        t_min: f32,
        t_max: f32,
    ) -> Option<RayHit> {
        let qo = [
            (origin[0] - self.origin_min[0]) * self.inv_scale[0],
            (origin[1] - self.origin_min[1]) * self.inv_scale[1],
            (origin[2] - self.origin_min[2]) * self.inv_scale[2],
        ];
        let qd = [
            dir[0] * self.inv_scale[0],
            dir[1] * self.inv_scale[1],
            dir[2] * self.inv_scale[2],
        ];
        let inv_qd = safe_inv_dir(qd);

        let mut best_t = t_max;
        let mut best_tri = u32::MAX;
        let mut stack = [0u32; TRAVERSAL_STACK_LEN];
        let mut sp = 1usize;
        stack[0] = 0;

        while sp > 0 {
            sp -= 1;
            let ni = stack[sp] as usize;
            let node = nodes[ni];
            let mn = [f32::from(node.min[0]), f32::from(node.min[1]), f32::from(node.min[2])];
            let mx = [f32::from(node.max[0]), f32::from(node.max[1]), f32::from(node.max[2])];
            if ray_aabb_t(qo, inv_qd, mn, mx, t_min, best_t).is_none() {
                continue;
            }
            if node.count > 0 {
                let start = node.first_or_right as usize;
                let end = start + node.count as usize;
                for (offset, tri) in self.indices[start..end].iter().enumerate() {
                    let q0 = vertices[tri[0] as usize];
                    let q1 = vertices[tri[1] as usize];
                    let q2 = vertices[tri[2] as usize];
                    let v0 = [f32::from(q0[0]), f32::from(q0[1]), f32::from(q0[2])];
                    let v1 = [f32::from(q1[0]), f32::from(q1[1]), f32::from(q1[2])];
                    let v2 = [f32::from(q2[0]), f32::from(q2[1]), f32::from(q2[2])];
                    if let Some(t) = ray_triangle(qo, qd, v0, v1, v2, t_min, best_t) {
                        best_t = t;
                        best_tri = (start + offset) as u32;
                    }
                }
            } else {
                let left = ni as u32 + 1;
                let right = node.first_or_right;
                let ln = nodes[left as usize];
                let rn = nodes[right as usize];
                let dl = ray_aabb_t(
                    qo,
                    inv_qd,
                    [f32::from(ln.min[0]), f32::from(ln.min[1]), f32::from(ln.min[2])],
                    [f32::from(ln.max[0]), f32::from(ln.max[1]), f32::from(ln.max[2])],
                    t_min,
                    best_t,
                );
                let dr = ray_aabb_t(
                    qo,
                    inv_qd,
                    [f32::from(rn.min[0]), f32::from(rn.min[1]), f32::from(rn.min[2])],
                    [f32::from(rn.max[0]), f32::from(rn.max[1]), f32::from(rn.max[2])],
                    t_min,
                    best_t,
                );
                push_children(&mut stack, &mut sp, left, right, dl, dr);
            }
        }

        if best_tri == u32::MAX {
            None
        } else {
            let tri = self.indices[best_tri as usize];
            let v0 = self.dequant_global(vertices[tri[0] as usize]);
            let v1 = self.dequant_global(vertices[tri[1] as usize]);
            let v2 = self.dequant_global(vertices[tri[2] as usize]);
            Some(RayHit {
                t: best_t,
                point: add3(origin, mul3(dir, best_t)),
                tri_index: best_tri,
                normal: unit_normal(v0, v1, v2),
            })
        }
    }

    fn raycast_general(
        &self,
        origin: [f32; 3],
        dir: [f32; 3],
        t_min: f32,
        t_max: f32,
    ) -> Option<RayHit> {
        let inv_dir = safe_inv_dir(dir);
        let qo = [
            (origin[0] - self.origin_min[0]) * self.inv_scale[0],
            (origin[1] - self.origin_min[1]) * self.inv_scale[1],
            (origin[2] - self.origin_min[2]) * self.inv_scale[2],
        ];
        let qd = [
            dir[0] * self.inv_scale[0],
            dir[1] * self.inv_scale[1],
            dir[2] * self.inv_scale[2],
        ];
        let inv_qd = safe_inv_dir(qd);

        let mut best_t = t_max;
        let mut best_tri = u32::MAX;
        let mut stack = [0u32; TRAVERSAL_STACK_LEN];
        let mut sp = 1usize;
        stack[0] = 0;

        while sp > 0 {
            sp -= 1;
            let ni = stack[sp] as usize;
            let (first_or_right, count, hit_box) = match &self.nodes {
                BvhNodes::U16(nodes) => {
                    let n = nodes[ni];
                    let mn = [f32::from(n.min[0]), f32::from(n.min[1]), f32::from(n.min[2])];
                    let mx = [f32::from(n.max[0]), f32::from(n.max[1]), f32::from(n.max[2])];
                    (n.first_or_right, n.count, ray_aabb_t(qo, inv_qd, mn, mx, t_min, best_t))
                }
                BvhNodes::F32(nodes) => {
                    let n = nodes[ni];
                    (n.first_or_right, n.count, ray_aabb_t(origin, inv_dir, n.min, n.max, t_min, best_t))
                }
            };
            if hit_box.is_none() {
                continue;
            }
            if count > 0 {
                let start = first_or_right as usize;
                let end = start + count as usize;
                for (offset, tri) in self.indices[start..end].iter().enumerate() {
                    let v0 = dequant_from_store(&self.vertices, tri[0], self.origin_min, self.scale);
                    let v1 = dequant_from_store(&self.vertices, tri[1], self.origin_min, self.scale);
                    let v2 = dequant_from_store(&self.vertices, tri[2], self.origin_min, self.scale);
                    if let Some(t) = ray_triangle(origin, dir, v0, v1, v2, t_min, best_t) {
                        best_t = t;
                        best_tri = (start + offset) as u32;
                    }
                }
            } else {
                let left = ni as u32 + 1;
                let right = first_or_right;
                let (dl, dr) = match &self.nodes {
                    BvhNodes::U16(nodes) => {
                        let ln = nodes[left as usize];
                        let rn = nodes[right as usize];
                        (
                            ray_aabb_t(
                                qo,
                                inv_qd,
                                [f32::from(ln.min[0]), f32::from(ln.min[1]), f32::from(ln.min[2])],
                                [f32::from(ln.max[0]), f32::from(ln.max[1]), f32::from(ln.max[2])],
                                t_min,
                                best_t,
                            ),
                            ray_aabb_t(
                                qo,
                                inv_qd,
                                [f32::from(rn.min[0]), f32::from(rn.min[1]), f32::from(rn.min[2])],
                                [f32::from(rn.max[0]), f32::from(rn.max[1]), f32::from(rn.max[2])],
                                t_min,
                                best_t,
                            ),
                        )
                    }
                    BvhNodes::F32(nodes) => (
                        ray_aabb_t(origin, inv_dir, nodes[left as usize].min, nodes[left as usize].max, t_min, best_t),
                        ray_aabb_t(origin, inv_dir, nodes[right as usize].min, nodes[right as usize].max, t_min, best_t),
                    ),
                };
                push_children(&mut stack, &mut sp, left, right, dl, dr);
            }
        }

        if best_tri == u32::MAX {
            None
        } else {
            let tri = self.indices[best_tri as usize];
            let v0 = dequant_from_store(&self.vertices, tri[0], self.origin_min, self.scale);
            let v1 = dequant_from_store(&self.vertices, tri[1], self.origin_min, self.scale);
            let v2 = dequant_from_store(&self.vertices, tri[2], self.origin_min, self.scale);
            Some(RayHit {
                t: best_t,
                point: add3(origin, mul3(dir, best_t)),
                tri_index: best_tri,
                normal: unit_normal(v0, v1, v2),
            })
        }
    }

    /// Zero-allocation any-hit occlusion check (`[u32; 64]` stack).
    #[inline]
    pub fn raycast_any(&self, origin: [f32; 3], dir: [f32; 3], t_min: f32, t_max: f32) -> bool {
        if self.nodes.is_empty() {
            return false;
        }
        if let (BvhNodes::U16(nodes), BvhVertices::GlobalU16(vertices)) =
            (&self.nodes, &self.vertices)
        {
            return self.raycast_any_global_u16_fast(nodes, vertices, origin, dir, t_min, t_max);
        }
        self.raycast_any_general(origin, dir, t_min, t_max)
    }

    #[inline]
    fn raycast_any_global_u16_fast(
        &self,
        nodes: &[BvhNodeU16],
        vertices: &[[u16; 3]],
        origin: [f32; 3],
        dir: [f32; 3],
        t_min: f32,
        t_max: f32,
    ) -> bool {
        let qo = [
            (origin[0] - self.origin_min[0]) * self.inv_scale[0],
            (origin[1] - self.origin_min[1]) * self.inv_scale[1],
            (origin[2] - self.origin_min[2]) * self.inv_scale[2],
        ];
        let qd = [
            dir[0] * self.inv_scale[0],
            dir[1] * self.inv_scale[1],
            dir[2] * self.inv_scale[2],
        ];
        let inv_qd = safe_inv_dir(qd);
        let mut stack = [0u32; TRAVERSAL_STACK_LEN];
        let mut sp = 1usize;
        stack[0] = 0;

        while sp > 0 {
            sp -= 1;
            let ni = stack[sp] as usize;
            let node = nodes[ni];
            let mn = [f32::from(node.min[0]), f32::from(node.min[1]), f32::from(node.min[2])];
            let mx = [f32::from(node.max[0]), f32::from(node.max[1]), f32::from(node.max[2])];
            if ray_aabb_t(qo, inv_qd, mn, mx, t_min, t_max).is_none() {
                continue;
            }
            if node.count > 0 {
                let start = node.first_or_right as usize;
                let end = start + node.count as usize;
                for tri in &self.indices[start..end] {
                    let q0 = vertices[tri[0] as usize];
                    let q1 = vertices[tri[1] as usize];
                    let q2 = vertices[tri[2] as usize];
                    let v0 = [f32::from(q0[0]), f32::from(q0[1]), f32::from(q0[2])];
                    let v1 = [f32::from(q1[0]), f32::from(q1[1]), f32::from(q1[2])];
                    let v2 = [f32::from(q2[0]), f32::from(q2[1]), f32::from(q2[2])];
                    if ray_triangle(qo, qd, v0, v1, v2, t_min, t_max).is_some() {
                        return true;
                    }
                }
            } else if sp + 2 <= TRAVERSAL_STACK_LEN {
                stack[sp] = node.first_or_right;
                stack[sp + 1] = ni as u32 + 1;
                sp += 2;
            }
        }
        false
    }

    fn raycast_any_general(&self, origin: [f32; 3], dir: [f32; 3], t_min: f32, t_max: f32) -> bool {
        let inv_dir = safe_inv_dir(dir);
        let qo = [
            (origin[0] - self.origin_min[0]) * self.inv_scale[0],
            (origin[1] - self.origin_min[1]) * self.inv_scale[1],
            (origin[2] - self.origin_min[2]) * self.inv_scale[2],
        ];
        let qd = [
            dir[0] * self.inv_scale[0],
            dir[1] * self.inv_scale[1],
            dir[2] * self.inv_scale[2],
        ];
        let inv_qd = safe_inv_dir(qd);
        let mut stack = [0u32; TRAVERSAL_STACK_LEN];
        let mut sp = 1usize;
        stack[0] = 0;

        while sp > 0 {
            sp -= 1;
            let ni = stack[sp] as usize;
            let (first_or_right, count, hit_box) = match &self.nodes {
                BvhNodes::U16(nodes) => {
                    let n = nodes[ni];
                    let mn = [f32::from(n.min[0]), f32::from(n.min[1]), f32::from(n.min[2])];
                    let mx = [f32::from(n.max[0]), f32::from(n.max[1]), f32::from(n.max[2])];
                    (
                        n.first_or_right,
                        n.count,
                        ray_aabb_t(qo, inv_qd, mn, mx, t_min, t_max).is_some(),
                    )
                }
                BvhNodes::F32(nodes) => {
                    let n = nodes[ni];
                    (
                        n.first_or_right,
                        n.count,
                        ray_aabb_t(origin, inv_dir, n.min, n.max, t_min, t_max).is_some(),
                    )
                }
            };
            if !hit_box {
                continue;
            }
            if count > 0 {
                let start = first_or_right as usize;
                let end = start + count as usize;
                for tri in &self.indices[start..end] {
                    let v0 = dequant_from_store(&self.vertices, tri[0], self.origin_min, self.scale);
                    let v1 = dequant_from_store(&self.vertices, tri[1], self.origin_min, self.scale);
                    let v2 = dequant_from_store(&self.vertices, tri[2], self.origin_min, self.scale);
                    if ray_triangle(origin, dir, v0, v1, v2, t_min, t_max).is_some() {
                        return true;
                    }
                }
            } else if sp + 2 <= TRAVERSAL_STACK_LEN {
                stack[sp] = first_or_right;
                stack[sp + 1] = ni as u32 + 1;
                sp += 2;
            }
        }
        false
    }

    /// Upward ceiling check matching open-sky semantics (`skill 2025`, zero allocations).
    #[inline]
    pub fn has_ceiling_within(&self, x: f32, y: f32, z_raw_ue2: f32, clearance: f32) -> bool {
        let t_max = clearance - 2.0;
        if !t_max.is_finite() || t_max <= 0.0 {
            return false;
        }
        self.raycast_any([x, y, z_raw_ue2 + 2.0], [0.0, 0.0, 1.0], 0.0, t_max)
    }

    /// Segment line-of-sight check between raw UE2 points `a` and `b` (zero allocations).
    #[inline]
    pub fn has_line_of_sight(&self, a: [f32; 3], b: [f32; 3]) -> bool {
        let d = sub3(b, a);
        let len = dot3(d, d).sqrt();
        if !len.is_finite() || len <= 1e-3 {
            return true;
        }
        let inv = len.recip();
        let dir = mul3(d, inv);
        !self.raycast_any(a, dir, 1.0e-2, (len - 1.0e-2).max(1.0e-2))
    }

    /// Zero-allocation swept-sphere collision cast from `start` to `end` with `radius`
    /// (`[u32; 64]` traversal stack, hardened `f64` Linahan `arXiv:1211.0059` narrowphase).
    ///
    /// Triangles are treated as two-sided; the returned `normal` is unit-length and points
    /// toward `start` (falling back to the oriented triangle normal or `[0.0, 0.0, 1.0]` only
    /// when contact separation is genuinely zero).
    ///
    /// Conservative `BvhNodeU16` padding:
    /// The reference builder (`src/bvh.rs::build_conservative_u16_nodes_for_indices`) rounds
    /// `node.min` down and `node.max` up to conservatively enclose triangle vertices. To remain
    /// sound even for encoders that truncate/round `u16` node bounds by up to one full `scale[a]`
    /// step AND for spheres starting outside `[origin_min, aabb_max]` within `radius` of a
    /// boundary triangle, each axis is padded in `f32` `q`-space by
    /// `ceil((radius + 1e-3 + scale[a]) * max(inv_scale[a], 1.0 / scale[a])) + 1`
    /// (plus `1e-5 * max(|qo[a]|, |qend[a]|)` float-rounding margin) without clamping the
    /// padded bounds to `[0, 65535]`.
    #[inline]
    pub fn sphere_cast(
        &self,
        start: [f32; 3],
        end: [f32; 3],
        radius: f32,
    ) -> Option<SphereHit> {
        if !radius.is_finite() || radius < 0.0 {
            return None;
        }
        if !start[0].is_finite()
            || !start[1].is_finite()
            || !start[2].is_finite()
            || !end[0].is_finite()
            || !end[1].is_finite()
            || !end[2].is_finite()
        {
            return None;
        }
        if self.nodes.is_empty() || self.indices.is_empty() {
            return None;
        }
        if radius == 0.0 {
            let d = sub3(end, start);
            let len = dot3(d, d).sqrt();
            if !len.is_finite() || len <= 1e-5 {
                return None;
            }
            let hit = self.raycast_segment(start, end)?;
            let t = (hit.t / len).clamp(0.0, 1.0);
            let mut normal = hit.normal;
            if dot3(normal, d) > 0.0 {
                normal = [-normal[0], -normal[1], -normal[2]];
            }
            return Some(SphereHit {
                t,
                center: hit.point,
                contact: hit.point,
                normal,
                tri_index: hit.tri_index,
                initial_overlap: hit.t == 0.0,
            });
        }
        if let (BvhNodes::U16(nodes), BvhVertices::GlobalU16(vertices)) =
            (&self.nodes, &self.vertices)
        {
            return self.sphere_cast_global_u16_fast(nodes, vertices, start, end, radius);
        }
        self.sphere_cast_general(start, end, radius)
    }

    #[inline]
    fn sphere_cast_global_u16_fast(
        &self,
        nodes: &[BvhNodeU16],
        vertices: &[[u16; 3]],
        start: [f32; 3],
        end: [f32; 3],
        radius: f32,
    ) -> Option<SphereHit> {
        let s64 = to_f64_3(start);
        let e64 = to_f64_3(end);
        let d64 = sub3_f64(e64, s64);
        let d_len_sq = dot3_f64(d64, d64);
        let is_zero_move = d_len_sq <= 1e-24;
        let r64 = f64::from(radius);

        let qo = [
            (start[0] - self.origin_min[0]) * self.inv_scale[0],
            (start[1] - self.origin_min[1]) * self.inv_scale[1],
            (start[2] - self.origin_min[2]) * self.inv_scale[2],
        ];
        let d_f32 = sub3(end, start);
        let qd = [
            d_f32[0] * self.inv_scale[0],
            d_f32[1] * self.inv_scale[1],
            d_f32[2] * self.inv_scale[2],
        ];
        let qend = add3(qo, qd);
        let inv_qd = safe_inv_dir(qd);

        let mut pad_q =
            compute_u16_pad_q(self.scale, self.inv_scale, r64, SPHERE_CAST_AABB_SKIN_F64);
        for a in 0..3 {
            pad_q[a] += 1e-5 * qo[a].abs().max(qend[a].abs());
        }

        let mut t_prune = if is_zero_move { 0.0f32 } else { 1.0f32 };
        let (mut seg_qmin, mut seg_qmax) = if is_zero_move {
            (
                [qo[0] - pad_q[0], qo[1] - pad_q[1], qo[2] - pad_q[2]],
                [qo[0] + pad_q[0], qo[1] + pad_q[1], qo[2] + pad_q[2]],
            )
        } else {
            (
                [
                    qo[0].min(qend[0]) - pad_q[0],
                    qo[1].min(qend[1]) - pad_q[1],
                    qo[2].min(qend[2]) - pad_q[2],
                ],
                [
                    qo[0].max(qend[0]) + pad_q[0],
                    qo[1].max(qend[1]) + pad_q[1],
                    qo[2].max(qend[2]) + pad_q[2],
                ],
            )
        };

        let mut best_tri = u32::MAX;
        let mut best_hit = SweepHitF64 {
            t: 1.0,
            dist_sq: f64::INFINITY,
            initial_overlap: false,
        };
        let mut stack = [0u32; TRAVERSAL_STACK_LEN];
        let mut sp = 1usize;
        stack[0] = 0;

        while sp > 0 {
            sp -= 1;
            let ni = stack[sp] as usize;
            let node = nodes[ni];
            let mn = [
                f32::from(node.min[0]),
                f32::from(node.min[1]),
                f32::from(node.min[2]),
            ];
            let mx = [
                f32::from(node.max[0]),
                f32::from(node.max[1]),
                f32::from(node.max[2]),
            ];
            if sphere_node_hit(qo, inv_qd, mn, mx, pad_q, t_prune).is_none() {
                continue;
            }
            if node.count > 0 {
                let start_idx = node.first_or_right as usize;
                let end_idx = start_idx + node.count as usize;
                for (offset, tri) in self.indices[start_idx..end_idx].iter().enumerate() {
                    let q0 = vertices[tri[0] as usize];
                    let q1 = vertices[tri[1] as usize];
                    let q2 = vertices[tri[2] as usize];
                    let tqmin_x = f32::from(q0[0].min(q1[0]).min(q2[0]));
                    let tqmax_x = f32::from(q0[0].max(q1[0]).max(q2[0]));
                    if tqmax_x < seg_qmin[0] || tqmin_x > seg_qmax[0] {
                        continue;
                    }
                    let tqmin_y = f32::from(q0[1].min(q1[1]).min(q2[1]));
                    let tqmax_y = f32::from(q0[1].max(q1[1]).max(q2[1]));
                    if tqmax_y < seg_qmin[1] || tqmin_y > seg_qmax[1] {
                        continue;
                    }
                    let tqmin_z = f32::from(q0[2].min(q1[2]).min(q2[2]));
                    let tqmax_z = f32::from(q0[2].max(q1[2]).max(q2[2]));
                    if tqmax_z < seg_qmin[2] || tqmin_z > seg_qmax[2] {
                        continue;
                    }
                    let v0 = self.dequant_global(q0);
                    let v1 = self.dequant_global(q1);
                    let v2 = self.dequant_global(q2);
                    let only_initial = is_zero_move || best_hit.initial_overlap;
                    let t_limit = if best_tri == u32::MAX {
                        1.0 + 1e-12
                    } else {
                        best_hit.t
                    };
                    if let Some(cand) = sweep_sphere_triangle_f64(
                        s64,
                        d64,
                        d_len_sq,
                        r64,
                        to_f64_3(v0),
                        to_f64_3(v1),
                        to_f64_3(v2),
                        t_limit,
                        only_initial,
                    ) {
                        let tri_idx = (start_idx + offset) as u32;
                        if is_better_sphere_hit(best_tri, best_hit, tri_idx, cand) {
                            best_tri = tri_idx;
                            best_hit = cand;
                            if best_hit.initial_overlap {
                                t_prune = 0.0;
                                seg_qmin = [qo[0] - pad_q[0], qo[1] - pad_q[1], qo[2] - pad_q[2]];
                                seg_qmax = [qo[0] + pad_q[0], qo[1] + pad_q[1], qo[2] + pad_q[2]];
                            } else {
                                let t_hi = (best_hit.t + 1e-6).min(1.0) as f32;
                                t_prune = t_hi;
                                let qcur = [
                                    qo[0] + qd[0] * t_hi,
                                    qo[1] + qd[1] * t_hi,
                                    qo[2] + qd[2] * t_hi,
                                ];
                                seg_qmin = [
                                    qo[0].min(qcur[0]) - pad_q[0],
                                    qo[1].min(qcur[1]) - pad_q[1],
                                    qo[2].min(qcur[2]) - pad_q[2],
                                ];
                                seg_qmax = [
                                    qo[0].max(qcur[0]) + pad_q[0],
                                    qo[1].max(qcur[1]) + pad_q[1],
                                    qo[2].max(qcur[2]) + pad_q[2],
                                ];
                            }
                        }
                    }
                }
            } else {
                let left = ni as u32 + 1;
                let right = node.first_or_right;
                let ln = nodes[left as usize];
                let rn = nodes[right as usize];
                let dl = sphere_node_hit(
                    qo,
                    inv_qd,
                    [
                        f32::from(ln.min[0]),
                        f32::from(ln.min[1]),
                        f32::from(ln.min[2]),
                    ],
                    [
                        f32::from(ln.max[0]),
                        f32::from(ln.max[1]),
                        f32::from(ln.max[2]),
                    ],
                    pad_q,
                    t_prune,
                );
                let dr = sphere_node_hit(
                    qo,
                    inv_qd,
                    [
                        f32::from(rn.min[0]),
                        f32::from(rn.min[1]),
                        f32::from(rn.min[2]),
                    ],
                    [
                        f32::from(rn.max[0]),
                        f32::from(rn.max[1]),
                        f32::from(rn.max[2]),
                    ],
                    pad_q,
                    t_prune,
                );
                push_children(&mut stack, &mut sp, left, right, dl, dr);
            }
        }

        if best_tri == u32::MAX {
            None
        } else {
            let tri = self.indices[best_tri as usize];
            let v0 = self.dequant_global(vertices[tri[0] as usize]);
            let v1 = self.dequant_global(vertices[tri[1] as usize]);
            let v2 = self.dequant_global(vertices[tri[2] as usize]);
            Some(finalize_sphere_hit(start, end, v0, v1, v2, best_tri, best_hit))
        }
    }

    fn sphere_cast_general(
        &self,
        start: [f32; 3],
        end: [f32; 3],
        radius: f32,
    ) -> Option<SphereHit> {
        let s64 = to_f64_3(start);
        let e64 = to_f64_3(end);
        let d64 = sub3_f64(e64, s64);
        let d_len_sq = dot3_f64(d64, d64);
        let is_zero_move = d_len_sq <= 1e-24;
        let r64 = f64::from(radius);

        let d_f32 = sub3(end, start);
        let inv_d = safe_inv_dir(d_f32);
        let qo = [
            (start[0] - self.origin_min[0]) * self.inv_scale[0],
            (start[1] - self.origin_min[1]) * self.inv_scale[1],
            (start[2] - self.origin_min[2]) * self.inv_scale[2],
        ];
        let qd = [
            d_f32[0] * self.inv_scale[0],
            d_f32[1] * self.inv_scale[1],
            d_f32[2] * self.inv_scale[2],
        ];
        let qend = add3(qo, qd);
        let inv_qd = safe_inv_dir(qd);

        let mut pad_q =
            compute_u16_pad_q(self.scale, self.inv_scale, r64, SPHERE_CAST_AABB_SKIN_F64);
        for a in 0..3 {
            pad_q[a] += 1e-5 * qo[a].abs().max(qend[a].abs());
        }
        let max_coord = start[0]
            .abs()
            .max(start[1].abs())
            .max(start[2].abs())
            .max(end[0].abs())
            .max(end[1].abs())
            .max(end[2].abs());
        let pad_w_scalar =
            (r64 + SPHERE_CAST_AABB_SKIN_F64 + 1e-5 * (f64::from(max_coord) + r64)) as f32;
        let pad_w = [pad_w_scalar; 3];

        let mut t_prune = if is_zero_move { 0.0f32 } else { 1.0f32 };
        let mut seg_wmin = if is_zero_move {
            sub3(start, pad_w)
        } else {
            sub3(min3(start, end), pad_w)
        };
        let mut seg_wmax = if is_zero_move {
            add3(start, pad_w)
        } else {
            add3(max3(start, end), pad_w)
        };

        let mut best_tri = u32::MAX;
        let mut best_hit = SweepHitF64 {
            t: 1.0,
            dist_sq: f64::INFINITY,
            initial_overlap: false,
        };
        let mut stack = [0u32; TRAVERSAL_STACK_LEN];
        let mut sp = 1usize;
        stack[0] = 0;

        while sp > 0 {
            sp -= 1;
            let ni = stack[sp] as usize;
            let (first_or_right, count, hit_box) = match &self.nodes {
                BvhNodes::U16(nodes) => {
                    let n = nodes[ni];
                    let mn = [
                        f32::from(n.min[0]),
                        f32::from(n.min[1]),
                        f32::from(n.min[2]),
                    ];
                    let mx = [
                        f32::from(n.max[0]),
                        f32::from(n.max[1]),
                        f32::from(n.max[2]),
                    ];
                    (
                        n.first_or_right,
                        n.count,
                        sphere_node_hit(qo, inv_qd, mn, mx, pad_q, t_prune),
                    )
                }
                BvhNodes::F32(nodes) => {
                    let n = nodes[ni];
                    (
                        n.first_or_right,
                        n.count,
                        sphere_node_hit(start, inv_d, n.min, n.max, pad_w, t_prune),
                    )
                }
            };
            if hit_box.is_none() {
                continue;
            }
            if count > 0 {
                let start_idx = first_or_right as usize;
                let end_idx = start_idx + count as usize;
                for (offset, tri) in self.indices[start_idx..end_idx].iter().enumerate() {
                    let v0 = dequant_from_store(&self.vertices, tri[0], self.origin_min, self.scale);
                    let v1 = dequant_from_store(&self.vertices, tri[1], self.origin_min, self.scale);
                    let v2 = dequant_from_store(&self.vertices, tri[2], self.origin_min, self.scale);
                    let tri_min = min3(min3(v0, v1), v2);
                    let tri_max = max3(max3(v0, v1), v2);
                    if tri_max[0] < seg_wmin[0]
                        || tri_min[0] > seg_wmax[0]
                        || tri_max[1] < seg_wmin[1]
                        || tri_min[1] > seg_wmax[1]
                        || tri_max[2] < seg_wmin[2]
                        || tri_min[2] > seg_wmax[2]
                    {
                        continue;
                    }
                    let only_initial = is_zero_move || best_hit.initial_overlap;
                    let t_limit = if best_tri == u32::MAX {
                        1.0 + 1e-12
                    } else {
                        best_hit.t
                    };
                    if let Some(cand) = sweep_sphere_triangle_f64(
                        s64,
                        d64,
                        d_len_sq,
                        r64,
                        to_f64_3(v0),
                        to_f64_3(v1),
                        to_f64_3(v2),
                        t_limit,
                        only_initial,
                    ) {
                        let tri_idx = (start_idx + offset) as u32;
                        if is_better_sphere_hit(best_tri, best_hit, tri_idx, cand) {
                            best_tri = tri_idx;
                            best_hit = cand;
                            if best_hit.initial_overlap {
                                t_prune = 0.0;
                                seg_wmin = sub3(start, pad_w);
                                seg_wmax = add3(start, pad_w);
                            } else {
                                let t_hi = (best_hit.t + 1e-6).min(1.0) as f32;
                                t_prune = t_hi;
                                let wcur = add3(start, mul3(d_f32, t_hi));
                                seg_wmin = sub3(min3(start, wcur), pad_w);
                                seg_wmax = add3(max3(start, wcur), pad_w);
                            }
                        }
                    }
                }
            } else {
                let left = ni as u32 + 1;
                let right = first_or_right;
                let (dl, dr) = match &self.nodes {
                    BvhNodes::U16(nodes) => {
                        let ln = nodes[left as usize];
                        let rn = nodes[right as usize];
                        (
                            sphere_node_hit(
                                qo,
                                inv_qd,
                                [
                                    f32::from(ln.min[0]),
                                    f32::from(ln.min[1]),
                                    f32::from(ln.min[2]),
                                ],
                                [
                                    f32::from(ln.max[0]),
                                    f32::from(ln.max[1]),
                                    f32::from(ln.max[2]),
                                ],
                                pad_q,
                                t_prune,
                            ),
                            sphere_node_hit(
                                qo,
                                inv_qd,
                                [
                                    f32::from(rn.min[0]),
                                    f32::from(rn.min[1]),
                                    f32::from(rn.min[2]),
                                ],
                                [
                                    f32::from(rn.max[0]),
                                    f32::from(rn.max[1]),
                                    f32::from(rn.max[2]),
                                ],
                                pad_q,
                                t_prune,
                            ),
                        )
                    }
                    BvhNodes::F32(nodes) => (
                        sphere_node_hit(
                            start,
                            inv_d,
                            nodes[left as usize].min,
                            nodes[left as usize].max,
                            pad_w,
                            t_prune,
                        ),
                        sphere_node_hit(
                            start,
                            inv_d,
                            nodes[right as usize].min,
                            nodes[right as usize].max,
                            pad_w,
                            t_prune,
                        ),
                    ),
                };
                push_children(&mut stack, &mut sp, left, right, dl, dr);
            }
        }

        if best_tri == u32::MAX {
            None
        } else {
            let tri = self.indices[best_tri as usize];
            let v0 = dequant_from_store(&self.vertices, tri[0], self.origin_min, self.scale);
            let v1 = dequant_from_store(&self.vertices, tri[1], self.origin_min, self.scale);
            let v2 = dequant_from_store(&self.vertices, tri[2], self.origin_min, self.scale);
            Some(finalize_sphere_hit(start, end, v0, v1, v2, best_tri, best_hit))
        }
    }

    /// Encodes the v1.0 `STATIC_LOS_BVH` section payload (48-byte subheader + verts + indices +
    /// optional `tri_meta` + 20 B `BvhNodeU16` or opt-in 32 B `BvhNodeF32` nodes).
    pub fn encode_payload(&self, out: &mut Vec<u8>) {
        out.reserve(self.serialized_bytes());
        let mut flags = 0u32;
        match &self.vertices {
            BvhVertices::GlobalU16(_) => {}
            BvhVertices::TileLocalU16 { .. } => flags |= BVH_FLAG_VERT_TILE_LOCAL_U16,
            BvhVertices::F32(_) => flags |= BVH_FLAG_VERT_F32,
        }
        if matches!(self.nodes, BvhNodes::F32(_)) {
            flags |= BVH_FLAG_NODE_F32;
        }
        if self.tri_meta.is_some() {
            flags |= BVH_FLAG_HAS_TRI_META;
        }
        out.extend_from_slice(&(self.vertices.len() as u32).to_le_bytes());
        out.extend_from_slice(&(self.indices.len() as u32).to_le_bytes());
        out.extend_from_slice(&(self.nodes.len() as u32).to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        for c in self.origin_min {
            out.extend_from_slice(&c.to_le_bytes());
        }
        for c in self.aabb_max {
            out.extend_from_slice(&c.to_le_bytes());
        }
        out.extend_from_slice(&self.max_quant_error_ue2.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());

        match &self.vertices {
            BvhVertices::GlobalU16(verts) => {
                for v in verts {
                    for c in v {
                        out.extend_from_slice(&c.to_le_bytes());
                    }
                }
            }
            BvhVertices::TileLocalU16 {
                local_scale,
                chunk_origins,
                chunk_vert_starts,
                vertices,
            } => {
                out.extend_from_slice(&(chunk_origins.len() as u32).to_le_bytes());
                out.extend_from_slice(&local_scale.to_le_bytes());
                for (co, &start) in chunk_origins.iter().zip(chunk_vert_starts.iter()) {
                    for c in co {
                        out.extend_from_slice(&c.to_le_bytes());
                    }
                    out.extend_from_slice(&start.to_le_bytes());
                }
                for v in vertices {
                    for c in v {
                        out.extend_from_slice(&c.to_le_bytes());
                    }
                }
            }
            BvhVertices::F32(verts) => {
                for v in verts {
                    for c in v {
                        out.extend_from_slice(&c.to_le_bytes());
                    }
                }
            }
        }

        for t in &self.indices {
            for i in t {
                out.extend_from_slice(&i.to_le_bytes());
            }
        }

        if let Some(meta) = &self.tri_meta {
            out.extend_from_slice(meta);
        }

        match &self.nodes {
            BvhNodes::U16(nodes) => {
                for n in nodes {
                    for c in n.min {
                        out.extend_from_slice(&c.to_le_bytes());
                    }
                    for c in n.max {
                        out.extend_from_slice(&c.to_le_bytes());
                    }
                    out.extend_from_slice(&n.first_or_right.to_le_bytes());
                    out.extend_from_slice(&n.count.to_le_bytes());
                }
            }
            BvhNodes::F32(nodes) => {
                for n in nodes {
                    for c in n.min {
                        out.extend_from_slice(&c.to_le_bytes());
                    }
                    for c in n.max {
                        out.extend_from_slice(&c.to_le_bytes());
                    }
                    out.extend_from_slice(&n.first_or_right.to_le_bytes());
                    out.extend_from_slice(&n.count.to_le_bytes());
                }
            }
        }
    }

    /// Validates `tri_meta` length invariant (`tri_meta.len() == indices.len()` when present)
    /// before encoding the v1.0 `STATIC_LOS_BVH` section payload.
    pub fn try_encode_payload(&self, out: &mut Vec<u8>) -> Result<()> {
        if let Some(meta) = &self.tri_meta
            && meta.len() != self.indices.len()
        {
            return Err(L2g2Error::format(format!(
                "STATIC_LOS_BVH tri_meta length {} != tri_count {}",
                meta.len(),
                self.indices.len()
            )));
        }
        self.encode_payload(out);
        Ok(())
    }

    /// Decodes a v1.0 `STATIC_LOS_BVH` payload with strict bounds, flag, acyclicity, and depth `< 64` validation.
    pub fn decode_payload(body: &[u8]) -> Result<Self> {
        if body.len() < BVH_SUBHEADER_LEN {
            return Err(L2g2Error::format(format!(
                "STATIC_LOS_BVH payload too short: {} bytes",
                body.len()
            )));
        }
        let vertex_count = read_u32(body, 0)? as usize;
        let index_count = read_u32(body, 4)? as usize;
        let node_count = read_u32(body, 8)? as usize;
        let flags = read_u32(body, 12)?;
        if (flags & !BVH_KNOWN_FLAGS) != 0 {
            return Err(L2g2Error::format(format!(
                "STATIC_LOS_BVH unknown flags: {flags:#010x}"
            )));
        }
        let is_tile_local = (flags & BVH_FLAG_VERT_TILE_LOCAL_U16) != 0;
        let is_vert_f32 = (flags & BVH_FLAG_VERT_F32) != 0;
        if is_tile_local && is_vert_f32 {
            return Err(L2g2Error::format(format!(
                "STATIC_LOS_BVH mutually exclusive vertex flags: {flags:#010x}"
            )));
        }
        let is_node_f32 = (flags & BVH_FLAG_NODE_F32) != 0;
        let has_tri_meta = (flags & BVH_FLAG_HAS_TRI_META) != 0;

        let origin_min = [read_f32(body, 16)?, read_f32(body, 20)?, read_f32(body, 24)?];
        let aabb_max = [read_f32(body, 28)?, read_f32(body, 32)?, read_f32(body, 36)?];
        for a in 0..3 {
            if !origin_min[a].is_finite() || !aabb_max[a].is_finite() || aabb_max[a] < origin_min[a]
            {
                return Err(L2g2Error::format(format!(
                    "STATIC_LOS_BVH invalid AABB on axis {a}: [{}, {}]",
                    origin_min[a], aabb_max[a]
                )));
            }
        }
        let max_quant_error_ue2 = read_f32(body, 40)?;
        if !max_quant_error_ue2.is_finite() || max_quant_error_ue2 < 0.0 {
            return Err(L2g2Error::format(format!(
                "STATIC_LOS_BVH invalid max_quant_err_u {max_quant_error_ue2}"
            )));
        }
        let reserved = read_u32(body, 44)?;
        if reserved != 0 {
            return Err(L2g2Error::format(format!(
                "STATIC_LOS_BVH non-zero reserved field: {reserved}"
            )));
        }

        let (scale, inv_scale) = if node_count == 0 && index_count == 0 && vertex_count == 0 {
            ([1.0; 3], [1.0; 3])
        } else {
            Self::compute_region_scaling(origin_min, aabb_max)
        };

        let mut off = BVH_SUBHEADER_LEN;
        let vertices = if is_tile_local {
            let chunk_count = read_u32(body, off)? as usize;
            let local_scale = read_f32(body, off + 4)?;
            off += 8;
            if !local_scale.is_finite() || local_scale <= 0.0 {
                return Err(L2g2Error::format(format!(
                    "STATIC_LOS_BVH invalid tile-local scale {local_scale}"
                )));
            }
            if vertex_count == 0 && chunk_count != 0 {
                return Err(L2g2Error::format(format!(
                    "STATIC_LOS_BVH empty vertex array with {chunk_count} chunks"
                )));
            }
            if vertex_count > 0 && chunk_count == 0 {
                return Err(L2g2Error::format(
                    "STATIC_LOS_BVH tile-local vertices missing chunk descriptors",
                ));
            }
            let chunk_bytes = chunk_count
                .checked_mul(16)
                .ok_or_else(|| L2g2Error::format("tile-local chunk table overflow"))?;
            if off.checked_add(chunk_bytes).is_none_or(|e| e > body.len()) {
                return Err(L2g2Error::format(
                    "STATIC_LOS_BVH truncated tile-local chunk table",
                ));
            }
            let mut chunk_origins = Vec::with_capacity(chunk_count);
            let mut chunk_vert_starts = Vec::with_capacity(chunk_count);
            for ci in 0..chunk_count {
                let co = [read_f32(body, off)?, read_f32(body, off + 4)?, read_f32(body, off + 8)?];
                if !co[0].is_finite() || !co[1].is_finite() || !co[2].is_finite() {
                    return Err(L2g2Error::format(format!(
                        "STATIC_LOS_BVH non-finite chunk origin at chunk {ci}"
                    )));
                }
                let start = read_u32(body, off + 12)?;
                off += 16;
                if ci == 0 && start != 0 {
                    return Err(L2g2Error::format(format!(
                        "STATIC_LOS_BVH first chunk start {start} != 0"
                    )));
                }
                if ci > 0 && start <= *chunk_vert_starts.last().unwrap_or(&0) {
                    return Err(L2g2Error::format(format!(
                        "STATIC_LOS_BVH non-increasing chunk start at chunk {ci}"
                    )));
                }
                if start as usize >= vertex_count {
                    return Err(L2g2Error::format(format!(
                        "STATIC_LOS_BVH chunk start {start} >= vertex_count {vertex_count}"
                    )));
                }
                chunk_origins.push(co);
                chunk_vert_starts.push(start);
            }
            let vbytes = vertex_count
                .checked_mul(6)
                .ok_or_else(|| L2g2Error::format("tile-local vertex overflow"))?;
            if off.checked_add(vbytes).is_none_or(|e| e > body.len()) {
                return Err(L2g2Error::format(
                    "STATIC_LOS_BVH truncated tile-local vertices",
                ));
            }
            let mut verts = Vec::with_capacity(vertex_count);
            for _ in 0..vertex_count {
                verts.push([read_u16(body, off)?, read_u16(body, off + 2)?, read_u16(body, off + 4)?]);
                off += 6;
            }
            BvhVertices::TileLocalU16 {
                local_scale,
                chunk_origins,
                chunk_vert_starts,
                vertices: verts,
            }
        } else if is_vert_f32 {
            let vbytes = vertex_count
                .checked_mul(12)
                .ok_or_else(|| L2g2Error::format("f32 vertex overflow"))?;
            if off.checked_add(vbytes).is_none_or(|e| e > body.len()) {
                return Err(L2g2Error::format("STATIC_LOS_BVH truncated f32 vertices"));
            }
            let mut verts = Vec::with_capacity(vertex_count);
            for _ in 0..vertex_count {
                let v = [read_f32(body, off)?, read_f32(body, off + 4)?, read_f32(body, off + 8)?];
                if !v[0].is_finite() || !v[1].is_finite() || !v[2].is_finite() {
                    return Err(L2g2Error::format("STATIC_LOS_BVH non-finite f32 vertex"));
                }
                verts.push(v);
                off += 12;
            }
            BvhVertices::F32(verts)
        } else {
            let vbytes = vertex_count
                .checked_mul(6)
                .ok_or_else(|| L2g2Error::format("global u16 vertex overflow"))?;
            if off.checked_add(vbytes).is_none_or(|e| e > body.len()) {
                return Err(L2g2Error::format(
                    "STATIC_LOS_BVH truncated global u16 vertices",
                ));
            }
            let mut verts = Vec::with_capacity(vertex_count);
            for _ in 0..vertex_count {
                verts.push([read_u16(body, off)?, read_u16(body, off + 2)?, read_u16(body, off + 4)?]);
                off += 6;
            }
            BvhVertices::GlobalU16(verts)
        };

        let ibytes = index_count
            .checked_mul(12)
            .ok_or_else(|| L2g2Error::format("index overflow"))?;
        if off.checked_add(ibytes).is_none_or(|e| e > body.len()) {
            return Err(L2g2Error::format(
                "STATIC_LOS_BVH truncated triangle indices",
            ));
        }
        let mut indices = Vec::with_capacity(index_count);
        for _ in 0..index_count {
            let a = read_u32(body, off)?;
            let b = read_u32(body, off + 4)?;
            let c = read_u32(body, off + 8)?;
            off += 12;
            if a as usize >= vertex_count || b as usize >= vertex_count || c as usize >= vertex_count
            {
                return Err(L2g2Error::format(
                    "STATIC_LOS_BVH vertex index out of bounds",
                ));
            }
            indices.push([a, b, c]);
        }

        let tri_meta = if has_tri_meta {
            if off.checked_add(index_count).is_none_or(|e| e > body.len()) {
                return Err(L2g2Error::format("STATIC_LOS_BVH truncated tri_meta"));
            }
            let m = body[off..off + index_count].to_vec();
            off += index_count;
            Some(m)
        } else {
            None
        };

        let node_stride = if is_node_f32 { 32 } else { 20 };
        let nbytes = node_count
            .checked_mul(node_stride)
            .ok_or_else(|| L2g2Error::format("node overflow"))?;
        let expected_end = off
            .checked_add(nbytes)
            .ok_or_else(|| L2g2Error::format("STATIC_LOS_BVH length overflow"))?;
        if expected_end != body.len() {
            return Err(L2g2Error::format(format!(
                "STATIC_LOS_BVH length mismatch: {} != {expected_end}",
                body.len()
            )));
        }

        let nodes = if is_node_f32 {
            let mut nvec = Vec::with_capacity(node_count);
            for _ in 0..node_count {
                let min = [read_f32(body, off)?, read_f32(body, off + 4)?, read_f32(body, off + 8)?];
                let max = [read_f32(body, off + 12)?, read_f32(body, off + 16)?, read_f32(body, off + 20)?];
                let first_or_right = read_u32(body, off + 24)?;
                let count = read_u32(body, off + 28)?;
                off += 32;
                for a in 0..3 {
                    if !min[a].is_finite() || !max[a].is_finite() || min[a] > max[a] {
                        return Err(L2g2Error::format(
                            "STATIC_LOS_BVH invalid f32 node bounds",
                        ));
                    }
                }
                nvec.push(BvhNodeF32 {
                    min,
                    max,
                    first_or_right,
                    count,
                });
            }
            BvhNodes::F32(nvec)
        } else {
            let mut nvec = Vec::with_capacity(node_count);
            for _ in 0..node_count {
                let min = [read_u16(body, off)?, read_u16(body, off + 2)?, read_u16(body, off + 4)?];
                let max = [read_u16(body, off + 6)?, read_u16(body, off + 8)?, read_u16(body, off + 10)?];
                let first_or_right = read_u32(body, off + 12)?;
                let count = read_u32(body, off + 16)?;
                off += 20;
                for a in 0..3 {
                    if min[a] > max[a] {
                        return Err(L2g2Error::format(
                            "STATIC_LOS_BVH invalid u16 node bounds",
                        ));
                    }
                }
                nvec.push(BvhNodeU16 {
                    min,
                    max,
                    first_or_right,
                    count,
                });
            }
            BvhNodes::U16(nvec)
        };

        let max_depth = match &nodes {
            BvhNodes::U16(nvec) => {
                validate_bvh_links(nvec.len(), indices.len(), |i| {
                    (nvec[i].first_or_right, nvec[i].count)
                })?
            }
            BvhNodes::F32(nvec) => {
                validate_bvh_links(nvec.len(), indices.len(), |i| {
                    (nvec[i].first_or_right, nvec[i].count)
                })?
            }
        };

        Ok(Self {
            origin_min,
            aabb_max,
            scale,
            inv_scale,
            max_quant_error_ue2,
            max_depth,
            nodes,
            vertices,
            indices,
            tri_meta,
            raw_vertex_count: index_count * 3,
        })
    }
}

/// Validates BVH2 link bounds, acyclicity (strict forward child ordering), and depth `< 64`.
pub fn validate_bvh_links<F>(node_count: usize, index_count: usize, get: F) -> Result<usize>
where
    F: Fn(usize) -> (u32, u32),
{
    if node_count == 0 {
        return Ok(0);
    }
    for i in 0..node_count {
        let (first_or_right, count) = get(i);
        if count > 0 {
            let end = (first_or_right as usize)
                .checked_add(count as usize)
                .ok_or_else(|| L2g2Error::format("BVH leaf range overflow"))?;
            if end > index_count {
                return Err(L2g2Error::format(format!(
                    "BVH leaf range {first_or_right}+{count} > {index_count}"
                )));
            }
        } else {
            if i + 1 >= node_count || first_or_right as usize >= node_count {
                return Err(L2g2Error::format(format!(
                    "BVH internal child out of bounds at node {i}"
                )));
            }
            // Strict forward DAG invariant (`left = i + 1 > i`, `right > i + 1`) prevents cycles.
            if first_or_right as usize <= i + 1 {
                return Err(L2g2Error::format(format!(
                    "BVH invalid right child ordering at node {i}"
                )));
            }
        }
    }
    let mut max_depth = 0usize;
    let mut stack = [(0u32, 0usize); TRAVERSAL_STACK_LEN];
    let mut sp = 1usize;
    stack[0] = (0, 0);
    while sp > 0 {
        sp -= 1;
        let (ni, depth) = stack[sp];
        if depth >= TRAVERSAL_STACK_LEN {
            return Err(L2g2Error::format(format!(
                "BVH traversal depth {depth} >= stack limit {TRAVERSAL_STACK_LEN}"
            )));
        }
        if depth > max_depth {
            max_depth = depth;
        }
        let (first_or_right, count) = get(ni as usize);
        if count == 0 {
            if depth + 1 >= TRAVERSAL_STACK_LEN || sp + 2 > TRAVERSAL_STACK_LEN {
                return Err(L2g2Error::format(format!(
                    "BVH traversal depth exceeds fixed stack capacity {TRAVERSAL_STACK_LEN}"
                )));
            }
            stack[sp] = (first_or_right, depth + 1);
            stack[sp + 1] = (ni + 1, depth + 1);
            sp += 2;
        }
    }
    Ok(max_depth)
}

#[inline]
pub fn dequant_from_store(
    store: &BvhVertices,
    vi: u32,
    origin_min: [f32; 3],
    scale: [f32; 3],
) -> [f32; 3] {
    match store {
        BvhVertices::GlobalU16(verts) => {
            let q = verts[vi as usize];
            [
                origin_min[0] + f32::from(q[0]) * scale[0],
                origin_min[1] + f32::from(q[1]) * scale[1],
                origin_min[2] + f32::from(q[2]) * scale[2],
            ]
        }
        BvhVertices::TileLocalU16 {
            local_scale,
            chunk_origins,
            chunk_vert_starts,
            vertices,
        } => {
            let cid = if chunk_vert_starts.len() <= 8 {
                let mut found = 0usize;
                for (i, &s) in chunk_vert_starts.iter().enumerate() {
                    if s <= vi {
                        found = i;
                    } else {
                        break;
                    }
                }
                found
            } else {
                chunk_vert_starts.partition_point(|&s| s <= vi).saturating_sub(1)
            };
            let co = chunk_origins[cid];
            let q = vertices[vi as usize];
            [
                co[0] + f32::from(q[0]) * *local_scale,
                co[1] + f32::from(q[1]) * *local_scale,
                co[2] + f32::from(q[2]) * *local_scale,
            ]
        }
        BvhVertices::F32(verts) => verts[vi as usize],
    }
}

#[inline]
pub fn push_children(
    stack: &mut [u32; TRAVERSAL_STACK_LEN],
    sp: &mut usize,
    left: u32,
    right: u32,
    dl: Option<f32>,
    dr: Option<f32>,
) {
    match (dl, dr) {
        (Some(tl), Some(tr)) if *sp + 2 <= TRAVERSAL_STACK_LEN => {
            if tl <= tr {
                stack[*sp] = right;
                stack[*sp + 1] = left;
            } else {
                stack[*sp] = left;
                stack[*sp + 1] = right;
            }
            *sp += 2;
        }
        (Some(_), None) if *sp < TRAVERSAL_STACK_LEN => {
            stack[*sp] = left;
            *sp += 1;
        }
        (None, Some(_)) if *sp < TRAVERSAL_STACK_LEN => {
            stack[*sp] = right;
            *sp += 1;
        }
        _ => {}
    }
}

#[inline]
pub fn safe_inv_dir(d: [f32; 3]) -> [f32; 3] {
    [
        if d[0].abs() > 1e-12 {
            1.0 / d[0]
        } else {
            f32::copysign(1e30, d[0])
        },
        if d[1].abs() > 1e-12 {
            1.0 / d[1]
        } else {
            f32::copysign(1e30, d[1])
        },
        if d[2].abs() > 1e-12 {
            1.0 / d[2]
        } else {
            f32::copysign(1e30, d[2])
        },
    ]
}

#[inline]
pub fn ray_aabb_t(
    o: [f32; 3],
    inv_d: [f32; 3],
    mn: [f32; 3],
    mx: [f32; 3],
    t_min: f32,
    t_max: f32,
) -> Option<f32> {
    let tx1 = (mn[0] - o[0]) * inv_d[0];
    let tx2 = (mx[0] - o[0]) * inv_d[0];
    let mut lo = tx1.min(tx2).max(t_min);
    let mut hi = tx1.max(tx2).min(t_max);

    let ty1 = (mn[1] - o[1]) * inv_d[1];
    let ty2 = (mx[1] - o[1]) * inv_d[1];
    lo = lo.max(ty1.min(ty2));
    hi = hi.min(ty1.max(ty2));

    let tz1 = (mn[2] - o[2]) * inv_d[2];
    let tz2 = (mx[2] - o[2]) * inv_d[2];
    lo = lo.max(tz1.min(tz2));
    hi = hi.min(tz1.max(tz2));

    (hi >= lo).then_some(lo)
}

/// Two-sided Möller–Trumbore ray-triangle intersection returning `t` in `[t_min, t_max]`.
#[inline]
pub fn ray_triangle(
    origin: [f32; 3],
    dir: [f32; 3],
    v0: [f32; 3],
    v1: [f32; 3],
    v2: [f32; 3],
    t_min: f32,
    t_max: f32,
) -> Option<f32> {
    let e1 = sub3(v1, v0);
    let e2 = sub3(v2, v0);
    let h = cross3(dir, e2);
    let det = dot3(e1, h);
    if det.abs() < 1e-8 {
        return None;
    }
    let inv_det = 1.0 / det;
    let s = sub3(origin, v0);
    let u = inv_det * dot3(s, h);
    if !(0.0..=1.0).contains(&u) {
        return None;
    }
    let q = cross3(s, e1);
    let v = inv_det * dot3(dir, q);
    if v < 0.0 || u + v > 1.0 {
        return None;
    }
    let t = inv_det * dot3(e2, q);
    (t >= t_min && t <= t_max).then_some(t)
}

#[inline]
pub fn min3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0].min(b[0]), a[1].min(b[1]), a[2].min(b[2])]
}
#[inline]
pub fn max3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0].max(b[0]), a[1].max(b[1]), a[2].max(b[2])]
}
#[inline]
pub fn sub3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
#[inline]
pub fn add3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
#[inline]
pub fn mul3(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}
#[inline]
pub fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
#[inline]
pub fn cross3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
#[inline]
pub fn unit_normal(v0: [f32; 3], v1: [f32; 3], v2: [f32; 3]) -> [f32; 3] {
    let n = cross3(sub3(v1, v0), sub3(v2, v0));
    let l2 = dot3(n, n);
    if l2 <= 1e-12 {
        [0.0, 0.0, 1.0]
    } else {
        mul3(n, l2.sqrt().recip())
    }
}

const SPHERE_CAST_AABB_SKIN_F64: f64 = 1e-3;

#[derive(Clone, Copy)]
struct SweepHitF64 {
    t: f64,
    dist_sq: f64,
    initial_overlap: bool,
}

#[inline]
fn is_better_sphere_hit(
    best_tri: u32,
    best_hit: SweepHitF64,
    cand_tri: u32,
    cand_hit: SweepHitF64,
) -> bool {
    if best_tri == u32::MAX {
        return true;
    }
    if best_hit.initial_overlap {
        cand_hit.initial_overlap
            && (cand_hit.dist_sq < best_hit.dist_sq
                || (cand_hit.dist_sq == best_hit.dist_sq && cand_tri < best_tri))
    } else if cand_hit.initial_overlap {
        true
    } else {
        cand_hit.t < best_hit.t || (cand_hit.t == best_hit.t && cand_tri < best_tri)
    }
}

#[inline]
fn compute_u16_pad_q(scale: [f32; 3], inv_scale: [f32; 3], radius: f64, skin: f64) -> [f32; 3] {
    let mut pad_q = [0.0f32; 3];
    for a in 0..3 {
        let s = f64::from(scale[a]).max(0.0);
        let inv_s = if s.is_finite() && s > 0.0 {
            f64::from(inv_scale[a]).max(1.0 / s)
        } else {
            f64::from(inv_scale[a]).max(0.0)
        };
        let raw = ((radius + skin + s) * inv_s).ceil() + 1.0;
        pad_q[a] = if raw.is_finite() && raw >= 0.0 {
            (raw * (1.0 + 1e-6) + 1e-3).ceil() as f32
        } else {
            f32::INFINITY
        };
    }
    pad_q
}

#[inline]
fn sphere_node_hit(
    o: [f32; 3],
    inv_d: [f32; 3],
    mn: [f32; 3],
    mx: [f32; 3],
    pad: [f32; 3],
    t_max: f32,
) -> Option<f32> {
    let pmn = [mn[0] - pad[0], mn[1] - pad[1], mn[2] - pad[2]];
    let pmx = [mx[0] + pad[0], mx[1] + pad[1], mx[2] + pad[2]];
    if t_max == 0.0 {
        (o[0] >= pmn[0]
            && o[0] <= pmx[0]
            && o[1] >= pmn[1]
            && o[1] <= pmx[1]
            && o[2] >= pmn[2]
            && o[2] <= pmx[2])
            .then_some(0.0)
    } else {
        ray_aabb_t(o, inv_d, pmn, pmx, 0.0, t_max)
    }
}

/// Hardened Jeff Linahan (`arXiv:1211.0059`) two-sided swept-sphere vs triangle test in `f64`,
/// shifted to `start = (0, 0, 0)` for maximal precision at large world coordinates.
#[allow(clippy::too_many_arguments)]
#[inline]
fn sweep_sphere_triangle_f64(
    start: [f64; 3],
    d: [f64; 3],
    d_len_sq: f64,
    radius: f64,
    v0: [f64; 3],
    v1: [f64; 3],
    v2: [f64; 3],
    t_limit: f64,
    only_initial_overlap: bool,
) -> Option<SweepHitF64> {
    let a = sub3_f64(v0, start);
    let b = sub3_f64(v1, start);
    let c = sub3_f64(v2, start);
    let e1 = sub3_f64(b, a);
    let e2 = sub3_f64(c, a);
    let e3 = sub3_f64(c, b);
    let max_edge_sq = dot3_f64(e1, e1).max(dot3_f64(e2, e2)).max(dot3_f64(e3, e3));
    if max_edge_sq <= 1e-24 {
        // All three vertices coincide within 1e-12 units: reject cleanly without NaN.
        return None;
    }

    let raw_n = cross3_f64(e1, e2);
    let n_len_sq = dot3_f64(raw_n, raw_n);
    let is_degenerate_face = n_len_sq <= 1e-20 * max_edge_sq * max_edge_sq;
    let r2 = radius * radius;

    // 1. Initial overlap at t = 0.0 (strictly inside radius).
    let closest0 = closest_point_on_triangle_f64([0.0, 0.0, 0.0], a, b, c, is_degenerate_face);
    let dist0_sq = dot3_f64(closest0, closest0);
    if dist0_sq < r2 {
        return Some(SweepHitF64 {
            t: 0.0,
            dist_sq: dist0_sq,
            initial_overlap: true,
        });
    }
    if only_initial_overlap {
        return None;
    }

    let mut best_t = t_limit;
    let mut found = false;

    // 2. Two-sided face plane check (offset +/- radius) + plane-slab early-reject.
    if !is_degenerate_face {
        let mut n = mul3_f64(raw_n, n_len_sq.sqrt().recip());
        let mut dist0 = -dot3_f64(a, n);
        if dist0 < 0.0 {
            n = [-n[0], -n[1], -n[2]];
            dist0 = -dist0;
        }
        let d_len = d_len_sq.sqrt();
        let nd = dot3_f64(n, d);
        let plane_eps = 1e-12 * radius.max(1.0);
        // Moving parallel to or away from a non-degenerate triangle plane while already
        // at or outside distance `radius`: sphere cannot penetrate the triangle and must
        // not snag on internal triangulation seam edges (PM_SlideMove invariant).
        if dist0 >= radius - plane_eps && nd >= -1e-15 * d_len {
            return None;
        }
        // Approaching, yet still strictly beyond `radius` at t = 1.0: cannot hit face, edge, or vertex.
        if dist0 > radius && dist0 + nd > radius + plane_eps {
            return None;
        }
        if dist0 >= radius && nd < -1e-15 * d_len {
            let t_face = (radius - dist0) / nd;
            if (0.0..=best_t).contains(&t_face) {
                let plane_p = sub3_f64(mul3_f64(d, t_face), mul3_f64(n, radius));
                if point_in_triangle_f64(plane_p, a, e1, e2, n_len_sq) {
                    best_t = t_face;
                    found = true;
                }
            }
        }
    }

    // 3. Three finite edge-cylinder hits clipped to axial parameter [0, edge_len].
    let edges = [(a, b), (b, c), (c, a)];
    for (p0, p1) in edges {
        let e = sub3_f64(p1, p0);
        let e_len_sq = dot3_f64(e, e);
        if e_len_sq <= 1e-24 {
            continue;
        }
        let e_len = e_len_sq.sqrt();
        let eu = mul3_f64(e, e_len.recip());
        let m = [-p0[0], -p0[1], -p0[2]];
        let m_proj = dot3_f64(m, eu);
        let d_proj = dot3_f64(d, eu);
        let m_perp = sub3_f64(m, mul3_f64(eu, m_proj));
        let d_perp = sub3_f64(d, mul3_f64(eu, d_proj));
        let qa = dot3_f64(d_perp, d_perp);
        if qa <= 1e-24 * d_len_sq {
            continue;
        }
        let qc = dot3_f64(m_perp, m_perp) - r2;
        if qc < 0.0 {
            // Starts inside infinite cylinder: any first contact with [p0, p1] hits a vertex sphere.
            continue;
        }
        let hb = dot3_f64(m_perp, d_perp);
        if let Some(t_edge) = solve_quadratic_entry_f64(qa, hb, qc, best_t) {
            let s = t_edge * d_proj + m_proj;
            if (0.0..=e_len).contains(&s) {
                best_t = t_edge;
                found = true;
            }
        }
    }

    // 4. Three vertex-sphere hits.
    for p in [a, b, c] {
        let m = [-p[0], -p[1], -p[2]];
        let qc = dot3_f64(m, m) - r2;
        if qc < 0.0 {
            continue;
        }
        let hb = dot3_f64(m, d);
        if let Some(t_vert) = solve_quadratic_entry_f64(d_len_sq, hb, qc, best_t) {
            best_t = t_vert;
            found = true;
        }
    }

    if found {
        Some(SweepHitF64 {
            t: best_t.clamp(0.0, 1.0),
            dist_sq: r2,
            initial_overlap: false,
        })
    } else {
        None
    }
}

#[inline]
fn finalize_sphere_hit(
    start: [f32; 3],
    end: [f32; 3],
    v0: [f32; 3],
    v1: [f32; 3],
    v2: [f32; 3],
    tri_index: u32,
    hit: SweepHitF64,
) -> SphereHit {
    let s64 = to_f64_3(start);
    let e64 = to_f64_3(end);
    let d64 = sub3_f64(e64, s64);
    let t64 = if hit.initial_overlap {
        0.0
    } else {
        hit.t.clamp(0.0, 1.0)
    };
    let d_rel = mul3_f64(d64, t64);
    let a = sub3_f64(to_f64_3(v0), s64);
    let b = sub3_f64(to_f64_3(v1), s64);
    let c = sub3_f64(to_f64_3(v2), s64);
    let e1 = sub3_f64(b, a);
    let e2 = sub3_f64(c, a);
    let e3 = sub3_f64(c, b);
    let raw_n = cross3_f64(e1, e2);
    let n_len_sq = dot3_f64(raw_n, raw_n);
    let max_edge_sq = dot3_f64(e1, e1).max(dot3_f64(e2, e2)).max(dot3_f64(e3, e3));
    let is_degenerate_face = max_edge_sq <= 1e-24 || n_len_sq <= 1e-20 * max_edge_sq * max_edge_sq;

    let contact_rel = closest_point_on_triangle_f64(d_rel, a, b, c, is_degenerate_face);
    let sep = sub3_f64(d_rel, contact_rel);
    let sep_len_sq = dot3_f64(sep, sep);
    let normal64 = if sep_len_sq > 1e-24 {
        mul3_f64(sep, sep_len_sq.sqrt().recip())
    } else if !is_degenerate_face {
        let mut n = mul3_f64(raw_n, n_len_sq.sqrt().recip());
        if dot3_f64(n, d64) > 0.0 {
            n = [-n[0], -n[1], -n[2]];
        }
        n
    } else {
        [0.0, 0.0, 1.0]
    };
    let center64 = add3_f64(s64, d_rel);
    let contact64 = add3_f64(s64, contact_rel);
    SphereHit {
        t: t64 as f32,
        center: [center64[0] as f32, center64[1] as f32, center64[2] as f32],
        contact: [contact64[0] as f32, contact64[1] as f32, contact64[2] as f32],
        normal: [normal64[0] as f32, normal64[1] as f32, normal64[2] as f32],
        tri_index,
        initial_overlap: hit.initial_overlap,
    }
}

/// Solves `qa * t^2 + 2.0 * hb * t + qc = 0` for the smallest root `t` in `[0.0, t_max]`
/// when `qa > 0.0` and `qc >= 0.0` (sphere starts outside or tangent).
#[inline]
fn solve_quadratic_entry_f64(qa: f64, hb: f64, qc: f64, t_max: f64) -> Option<f64> {
    if hb >= 0.0 {
        return None;
    }
    let mut disc = hb * hb - qa * qc;
    if disc < 0.0 {
        // Scale-invariant tolerance converts exact-tangent f64 rounding into a hit
        // without turning macroscopic near-misses into false hits.
        let tol = 1e-13 * (hb * hb + qa * qc);
        if disc >= -tol {
            disc = 0.0;
        } else {
            return None;
        }
    }
    let q = -hb + disc.sqrt();
    if q <= 0.0 {
        return None;
    }
    let t = qc / q;
    (t.is_finite() && (0.0..=t_max).contains(&t)).then_some(t)
}

#[inline]
fn point_in_triangle_f64(
    p: [f64; 3],
    a: [f64; 3],
    e0: [f64; 3],
    e1: [f64; 3],
    denom: f64,
) -> bool {
    if denom <= 0.0 {
        return false;
    }
    let ap = sub3_f64(p, a);
    let d00 = dot3_f64(e0, e0);
    let d01 = dot3_f64(e0, e1);
    let d11 = dot3_f64(e1, e1);
    let d20 = dot3_f64(ap, e0);
    let d21 = dot3_f64(ap, e1);
    let det = d00 * d11 - d01 * d01;
    if det <= 0.0 {
        return false;
    }
    let inv_det = 1.0 / det;
    let v = (d11 * d20 - d01 * d21) * inv_det;
    let w = (d00 * d21 - d01 * d20) * inv_det;
    let u = 1.0 - v - w;
    const BARY_EPS: f64 = 1e-10;
    u >= -BARY_EPS && v >= -BARY_EPS && w >= -BARY_EPS
}

#[inline]
fn closest_point_on_segment_f64(p: [f64; 3], a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    let ab = sub3_f64(b, a);
    let len_sq = dot3_f64(ab, ab);
    if len_sq <= 1e-24 {
        return a;
    }
    let t = (dot3_f64(sub3_f64(p, a), ab) / len_sq).clamp(0.0, 1.0);
    add3_f64(a, mul3_f64(ab, t))
}

#[inline]
fn closest_point_on_triangle_f64(
    p: [f64; 3],
    a: [f64; 3],
    b: [f64; 3],
    c: [f64; 3],
    is_degenerate_face: bool,
) -> [f64; 3] {
    if is_degenerate_face {
        return closest_point_on_tri_edges_f64(p, a, b, c);
    }
    let ab = sub3_f64(b, a);
    let ac = sub3_f64(c, a);
    let ap = sub3_f64(p, a);
    let d1 = dot3_f64(ab, ap);
    let d2 = dot3_f64(ac, ap);
    if d1 <= 0.0 && d2 <= 0.0 {
        return a;
    }

    let bp = sub3_f64(p, b);
    let d3 = dot3_f64(ab, bp);
    let d4 = dot3_f64(ac, bp);
    if d3 >= 0.0 && d4 <= d3 {
        return b;
    }

    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        let denom = d1 - d3;
        if denom > 0.0 {
            return add3_f64(a, mul3_f64(ab, d1 / denom));
        }
        return a;
    }

    let cp = sub3_f64(p, c);
    let d5 = dot3_f64(ab, cp);
    let d6 = dot3_f64(ac, cp);
    if d6 >= 0.0 && d5 <= d6 {
        return c;
    }

    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        let denom = d2 - d6;
        if denom > 0.0 {
            return add3_f64(a, mul3_f64(ac, d2 / denom));
        }
        return a;
    }

    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
        let denom = (d4 - d3) + (d5 - d6);
        if denom > 0.0 {
            return add3_f64(b, mul3_f64(sub3_f64(c, b), (d4 - d3) / denom));
        }
        return b;
    }

    let sum = va + vb + vc;
    if sum <= 0.0 || !sum.is_finite() {
        return closest_point_on_tri_edges_f64(p, a, b, c);
    }
    let inv = 1.0 / sum;
    let v = vb * inv;
    let w = vc * inv;
    add3_f64(add3_f64(a, mul3_f64(ab, v)), mul3_f64(ac, w))
}

#[inline]
fn closest_point_on_tri_edges_f64(
    p: [f64; 3],
    a: [f64; 3],
    b: [f64; 3],
    c: [f64; 3],
) -> [f64; 3] {
    let q0 = closest_point_on_segment_f64(p, a, b);
    let q1 = closest_point_on_segment_f64(p, b, c);
    let q2 = closest_point_on_segment_f64(p, c, a);
    let d0 = sub3_f64(p, q0);
    let d1 = sub3_f64(p, q1);
    let d2 = sub3_f64(p, q2);
    let s0 = dot3_f64(d0, d0);
    let s1 = dot3_f64(d1, d1);
    let s2 = dot3_f64(d2, d2);
    if s0 <= s1 && s0 <= s2 {
        q0
    } else if s1 <= s2 {
        q1
    } else {
        q2
    }
}

#[inline]
fn to_f64_3(v: [f32; 3]) -> [f64; 3] {
    [f64::from(v[0]), f64::from(v[1]), f64::from(v[2])]
}
#[inline]
fn sub3_f64(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
#[inline]
fn add3_f64(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
#[inline]
fn mul3_f64(a: [f64; 3], s: f64) -> [f64; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}
#[inline]
fn dot3_f64(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
#[inline]
fn cross3_f64(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
