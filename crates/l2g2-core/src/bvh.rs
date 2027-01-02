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

/// Strict per-axis L-infinity quantization error ceiling for v1.0 (UE2 units).
pub const MAX_QUANT_ERR_LIMIT_UE2: f32 = 0.5;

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
