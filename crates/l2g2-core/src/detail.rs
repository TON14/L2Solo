//! Zero-dependency pure-safe-Rust runtime representation, `RDM1` codec,
//! barycentric height evaluation, polyline draping, and pruning remap for
//! `L2G2` Section `0x0006` (`NAVMESH_DETAIL`, optional, `RawUe2`).

use crate::crc32::crc32;
use crate::error::{L2g2Error, Result};
use crate::navmesh::NavMeshData;
use crate::types::{REGION_WORLD_SIZE, read_f32, read_u16, read_u32};

/// Payload magic for `L2G2` Section `0x0006` (`NAVMESH_DETAIL`).
pub const NAVMESH_DETAIL_MAGIC: [u8; 4] = *b"RDM1";
pub const NAVMESH_DETAIL_FORMAT_VERSION: u8 = 1;
pub const NAVMESH_DETAIL_HEADER_LEN: usize = 36;
pub const DETAIL_DESC_LEN: usize = 8;
pub const DETAIL_POLY_HEADER_LEN: usize = 22;

/// Known `RDM1` header flag bits (currently none; reserved for future extensions).
pub const NAVMESH_DETAIL_KNOWN_FLAGS: u8 = 0;

/// Per-poly flag: vertices are stored as exact little-endian `f32` `[x, y, z]` (`12 B/vert`)
/// instead of quantized `u16` XY + `i16` quarter-unit Z relative to `base_z` (`6 B/vert`).
pub const DETAIL_DESC_FLAG_EXACT_F32: u8 = 1 << 0;
/// Per-poly flag: triangle indices are `u16` LE (`6 B/tri`) instead of `u8` (`3 B/tri`).
/// Automatically enabled whenever `vert_count > 255`.
pub const DETAIL_DESC_FLAG_U16_INDICES: u8 = 1 << 1;
/// All valid per-poly `sub_flags` bits.
pub const DETAIL_DESC_KNOWN_FLAGS: u8 =
    DETAIL_DESC_FLAG_EXACT_F32 | DETAIL_DESC_FLAG_U16_INDICES;

/// Default flatness threshold (UE2 units) below which a poly's detail mesh is omitted.
pub const DETAIL_FLAT_OMIT_EPS_U: f32 = 2.0;
/// Fixed quarter-unit Z quantization step (`0.25u` per `i16` LSB, range `±8191.75u` from `base_z`).
pub const DETAIL_Z_QUANT_STEP_U: f32 = 0.25;
/// Default deviation tolerance (UE2 units) for [`NavMeshDetail::drape_polyline_z`].
pub const DETAIL_DEFAULT_DRAPE_EPS_U: f32 = 8.0;

const BARY_PASS1_EPS: f32 = 1e-3;
const BARY_PASS2_MAX_DIST_SQ: f32 = 1.0;
const TRI_AREA2_EPS: f32 = 1e-6;
const MAX_DRAPE_SAMPLES_PER_SEG: usize = 4096;

/// Compact `8`-byte per-`RNM1`-polygon descriptor inside `RDM1`.
///
/// Flat-omitted polygons have `data_offset == 0`, `vert_count == 0`, and `tri_count == 0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DetailPolyDesc {
    pub data_offset: u32,
    pub vert_count: u16,
    pub tri_count: u16,
}

impl DetailPolyDesc {
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.tri_count == 0
    }
}

/// Decoded `22`-byte per-non-empty-polygon header stored in the `RDM1` payload blob.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DetailPolyHeader {
    pub sub_flags: u8,
    pub min_x: f32,
    pub min_y: f32,
    pub max_x: f32,
    pub max_y: f32,
    pub base_z: f32,
}

impl DetailPolyHeader {
    #[inline]
    pub const fn is_exact_f32(&self) -> bool {
        (self.sub_flags & DETAIL_DESC_FLAG_EXACT_F32) != 0
    }

    #[inline]
    pub const fn uses_u16_indices(&self) -> bool {
        (self.sub_flags & DETAIL_DESC_FLAG_U16_INDICES) != 0
    }
}

/// Single-polygon input used by [`NavMeshDetail::build_from_polys`].
#[derive(Clone, Debug, PartialEq)]
pub struct PolyDetailInput {
    pub vertices: Vec<[f32; 3]>,
    pub triangles: Vec<[u32; 3]>,
    /// When `true`, store exact `f32` vertices instead of quantized `u16` XY + `i16` Z.
    pub force_exact_f32: bool,
}

/// Sequential builder for compact `RDM1` payloads with strict overflow and index checks.
#[derive(Clone, Debug)]
pub struct NavMeshDetailBuilder {
    rnm1_poly_count: u32,
    rnm1_crc32: u32,
    descriptors: Vec<DetailPolyDesc>,
    payload: Vec<u8>,
    non_empty_poly_count: u32,
}

impl NavMeshDetailBuilder {
    /// Creates a new sequential builder matching `rnm1_poly_count` and `rnm1_crc32`.
    pub fn new(rnm1_poly_count: u32, rnm1_crc32: u32) -> Self {
        Self::with_capacity(rnm1_poly_count, rnm1_crc32, 0)
    }

    /// Creates a new sequential builder with preallocated payload capacity.
    pub fn with_capacity(rnm1_poly_count: u32, rnm1_crc32: u32, payload_bytes: usize) -> Self {
        Self {
            rnm1_poly_count,
            rnm1_crc32,
            descriptors: Vec::with_capacity(rnm1_poly_count as usize),
            payload: Vec::with_capacity(payload_bytes),
            non_empty_poly_count: 0,
        }
    }

    /// Appends a flat-omitted polygon descriptor (`tri_count == 0`, `0 B` payload).
    pub fn push_empty(&mut self) -> Result<u32> {
        let pid = self.descriptors.len();
        if pid >= self.rnm1_poly_count as usize {
            return Err(L2g2Error::format(format!(
                "RDM1 builder poly count overflow: attempting to push poly {pid} >= {}",
                self.rnm1_poly_count
            )));
        }
        self.descriptors.push(DetailPolyDesc {
            data_offset: 0,
            vert_count: 0,
            tri_count: 0,
        });
        Ok(pid as u32)
    }

    /// Appends a polygon detail submesh, automatically selecting `u8` local indices when
    /// `verts.len() <= 255` and `u16` local indices when `verts.len() > 255`.
    ///
    /// Automatically promotes to exact `f32` vertices when `i16` quarter-unit Z quantization
    /// relative to `base_z` would overflow `i16`. Returns `Err` (never silently truncates)
    /// if `verts.len() > u16::MAX`, `tris.len() > u16::MAX`, any float is non-finite, or
    /// any triangle index is out of range.
    pub fn push_poly(
        &mut self,
        verts: &[[f32; 3]],
        tris: &[[u32; 3]],
        force_exact_f32: bool,
    ) -> Result<u32> {
        let pid = self.descriptors.len();
        if pid >= self.rnm1_poly_count as usize {
            return Err(L2g2Error::format(format!(
                "RDM1 builder poly count overflow: attempting to push poly {pid} >= {}",
                self.rnm1_poly_count
            )));
        }
        if verts.is_empty() && tris.is_empty() {
            return self.push_empty();
        }
        if verts.len() < 3 || tris.is_empty() {
            return Err(L2g2Error::format(format!(
                "RDM1 poly {pid} invalid counts: vert_count={}, tri_count={}",
                verts.len(),
                tris.len()
            )));
        }
        if verts.len() > u16::MAX as usize {
            return Err(L2g2Error::format(format!(
                "RDM1 poly {pid} vert_count {} exceeds u16::MAX ({})",
                verts.len(),
                u16::MAX
            )));
        }
        if tris.len() > u16::MAX as usize {
            return Err(L2g2Error::format(format!(
                "RDM1 poly {pid} tri_count {} exceeds u16::MAX ({})",
                tris.len(),
                u16::MAX
            )));
        }

        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut min_z = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        let mut max_z = f32::NEG_INFINITY;
        for (vi, v) in verts.iter().enumerate() {
            if !v[0].is_finite() || !v[1].is_finite() || !v[2].is_finite() {
                return Err(L2g2Error::format(format!(
                    "RDM1 poly {pid} vertex {vi} has non-finite coordinates"
                )));
            }
            min_x = min_x.min(v[0]);
            min_y = min_y.min(v[1]);
            min_z = min_z.min(v[2]);
            max_x = max_x.max(v[0]);
            max_y = max_y.max(v[1]);
            max_z = max_z.max(v[2]);
        }

        for (ti, tri) in tris.iter().enumerate() {
            for &idx in tri {
                if idx as usize >= verts.len() {
                    return Err(L2g2Error::format(format!(
                        "RDM1 poly {pid} triangle {ti} index {idx} >= vert_count {}",
                        verts.len()
                    )));
                }
            }
        }

        let base_z = ((f64::from(min_z) + f64::from(max_z)) * 0.5) as f32;
        let span_x = max_x - min_x;
        let span_y = max_y - min_y;

        let mut use_exact_f32 =
            force_exact_f32 || !span_x.is_finite() || !span_y.is_finite() || !base_z.is_finite();
        if !use_exact_f32 {
            let inv_step = 1.0 / DETAIL_Z_QUANT_STEP_U;
            for v in verts {
                let qz_f = ((v[2] - base_z) * inv_step).round();
                if !qz_f.is_finite()
                    || qz_f < f32::from(i16::MIN)
                    || qz_f > f32::from(i16::MAX)
                {
                    use_exact_f32 = true;
                    break;
                }
            }
        }

        let use_u16_indices = verts.len() > u8::MAX as usize;
        let mut sub_flags = 0u8;
        if use_exact_f32 {
            sub_flags |= DETAIL_DESC_FLAG_EXACT_F32;
        }
        if use_u16_indices {
            sub_flags |= DETAIL_DESC_FLAG_U16_INDICES;
        }

        let data_offset = u32::try_from(self.payload.len())
            .map_err(|_| L2g2Error::format("RDM1 payload exceeds u32 byte offset limit"))?;

        let vert_bytes = if use_exact_f32 {
            verts.len() * 12
        } else {
            verts.len() * 6
        };
        let tri_bytes = if use_u16_indices {
            tris.len() * 6
        } else {
            tris.len() * 3
        };
        let entry_bytes = DETAIL_POLY_HEADER_LEN + vert_bytes + tri_bytes;
        if self.payload.len().checked_add(entry_bytes).is_none_or(|n| n > u32::MAX as usize) {
            return Err(L2g2Error::format("RDM1 payload length overflows u32"));
        }

        self.payload.reserve(entry_bytes);
        self.payload.push(sub_flags);
        self.payload.push(0); // reserved
        self.payload.extend_from_slice(&min_x.to_le_bytes());
        self.payload.extend_from_slice(&min_y.to_le_bytes());
        self.payload.extend_from_slice(&max_x.to_le_bytes());
        self.payload.extend_from_slice(&max_y.to_le_bytes());
        self.payload.extend_from_slice(&base_z.to_le_bytes());

        if use_exact_f32 {
            for v in verts {
                self.payload.extend_from_slice(&v[0].to_le_bytes());
                self.payload.extend_from_slice(&v[1].to_le_bytes());
                self.payload.extend_from_slice(&v[2].to_le_bytes());
            }
        } else {
            let inv_step = 1.0 / DETAIL_Z_QUANT_STEP_U;
            for v in verts {
                let qx = if span_x > 0.0 {
                    (((v[0] - min_x) / span_x) * 65535.0)
                        .round()
                        .clamp(0.0, 65535.0) as u16
                } else {
                    0
                };
                let qy = if span_y > 0.0 {
                    (((v[1] - min_y) / span_y) * 65535.0)
                        .round()
                        .clamp(0.0, 65535.0) as u16
                } else {
                    0
                };
                let qz = ((v[2] - base_z) * inv_step).round() as i16;
                self.payload.extend_from_slice(&qx.to_le_bytes());
                self.payload.extend_from_slice(&qy.to_le_bytes());
                self.payload.extend_from_slice(&qz.to_le_bytes());
            }
        }

        if use_u16_indices {
            for tri in tris {
                for &idx in tri {
                    self.payload.extend_from_slice(&(idx as u16).to_le_bytes());
                }
            }
        } else {
            for tri in tris {
                for &idx in tri {
                    self.payload.push(idx as u8);
                }
            }
        }

        self.descriptors.push(DetailPolyDesc {
            data_offset,
            vert_count: verts.len() as u16,
            tri_count: tris.len() as u16,
        });
        self.non_empty_poly_count += 1;
        Ok(pid as u32)
    }

    /// Finalizes the [`NavMeshDetail`], verifying exact polygon count and finite error bounds.
    pub fn finish(
        self,
        terrain_interior_err_u: f32,
        other_max_err_u: f32,
    ) -> Result<NavMeshDetail> {
        if self.descriptors.len() != self.rnm1_poly_count as usize {
            return Err(L2g2Error::format(format!(
                "RDM1 builder pushed {} polys, expected {}",
                self.descriptors.len(),
                self.rnm1_poly_count
            )));
        }
        validate_err_bounds(terrain_interior_err_u, other_max_err_u)?;
        Ok(NavMeshDetail {
            flags: 0,
            rnm1_poly_count: self.rnm1_poly_count,
            rnm1_crc32: self.rnm1_crc32,
            terrain_interior_err_u,
            other_max_err_u,
            non_empty_poly_count: self.non_empty_poly_count,
            descriptors: self.descriptors,
            payload: self.payload,
        })
    }
}

/// Compact runtime `RDM1` (`SECTION_KIND_NAVMESH_DETAIL = 0x0006`) detail heightmesh.
#[derive(Clone, Debug, PartialEq)]
pub struct NavMeshDetail {
    flags: u8,
    rnm1_poly_count: u32,
    rnm1_crc32: u32,
    terrain_interior_err_u: f32,
    other_max_err_u: f32,
    non_empty_poly_count: u32,
    descriptors: Vec<DetailPolyDesc>,
    payload: Vec<u8>,
}

impl NavMeshDetail {
    /// Builds an [`NavMeshDetail`] from a dense slice indexed by `RNM1` `poly_id`.
    pub fn build_from_polys(
        rnm1_poly_count: u32,
        rnm1_crc32: u32,
        terrain_interior_err_u: f32,
        other_max_err_u: f32,
        polys: &[Option<PolyDetailInput>],
    ) -> Result<Self> {
        if polys.len() != rnm1_poly_count as usize {
            return Err(L2g2Error::format(format!(
                "RDM1 polys slice len {} != rnm1_poly_count {}",
                polys.len(),
                rnm1_poly_count
            )));
        }
        let mut builder = NavMeshDetailBuilder::new(rnm1_poly_count, rnm1_crc32);
        for entry in polys {
            match entry {
                None => {
                    builder.push_empty()?;
                }
                Some(p) => {
                    builder.push_poly(&p.vertices, &p.triangles, p.force_exact_f32)?;
                }
            }
        }
        builder.finish(terrain_interior_err_u, other_max_err_u)
    }

    #[inline]
    pub const fn flags(&self) -> u8 {
        self.flags
    }

    #[inline]
    pub const fn rnm1_poly_count(&self) -> u32 {
        self.rnm1_poly_count
    }

    #[inline]
    pub const fn rnm1_crc32(&self) -> u32 {
        self.rnm1_crc32
    }

    #[inline]
    pub const fn terrain_interior_err_u(&self) -> f32 {
        self.terrain_interior_err_u
    }

    #[inline]
    pub const fn other_max_err_u(&self) -> f32 {
        self.other_max_err_u
    }

    #[inline]
    pub const fn non_empty_poly_count(&self) -> u32 {
        self.non_empty_poly_count
    }

    #[inline]
    pub fn descriptors(&self) -> &[DetailPolyDesc] {
        &self.descriptors
    }

    #[inline]
    pub fn descriptor(&self, poly_id: u32) -> Option<DetailPolyDesc> {
        self.descriptors.get(poly_id as usize).copied()
    }

    #[inline]
    pub fn has_poly_detail(&self, poly_id: u32) -> bool {
        self.descriptors
            .get(poly_id as usize)
            .is_some_and(|d| !d.is_empty())
    }

    #[inline]
    pub fn payload_bytes(&self) -> &[u8] {
        &self.payload
    }

    /// Reads the `22`-byte sub-header for a non-empty polygon detail entry.
    #[inline]
    pub fn poly_header(&self, poly_id: u32) -> Option<DetailPolyHeader> {
        let desc = self.descriptor(poly_id)?;
        if desc.is_empty() {
            return None;
        }
        let off = desc.data_offset as usize;
        read_poly_header(&self.payload, off).ok()
    }

    /// Exact encoded payload byte length for Section `0x0006`.
    #[inline]
    pub fn serialized_bytes(&self) -> usize {
        NAVMESH_DETAIL_HEADER_LEN + self.descriptors.len() * DETAIL_DESC_LEN + self.payload.len()
    }

    /// Exact measured heap + struct bytes held by this detail heightmesh.
    #[inline]
    pub fn ram_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.descriptors.capacity() * std::mem::size_of::<DetailPolyDesc>()
            + self.payload.capacity()
    }

    /// Encodes Section `0x0006` (`RDM1`) payload bytes.
    pub fn encode_payload(&self, out: &mut Vec<u8>) {
        out.reserve(self.serialized_bytes());
        out.extend_from_slice(&NAVMESH_DETAIL_MAGIC);
        out.push(NAVMESH_DETAIL_FORMAT_VERSION);
        out.push(self.flags);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&self.rnm1_poly_count.to_le_bytes());
        out.extend_from_slice(&self.rnm1_crc32.to_le_bytes());
        out.extend_from_slice(&self.terrain_interior_err_u.to_le_bytes());
        out.extend_from_slice(&self.other_max_err_u.to_le_bytes());
        out.extend_from_slice(&self.non_empty_poly_count.to_le_bytes());
        out.extend_from_slice(&(self.payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());

        for d in &self.descriptors {
            out.extend_from_slice(&d.data_offset.to_le_bytes());
            out.extend_from_slice(&d.vert_count.to_le_bytes());
            out.extend_from_slice(&d.tri_count.to_le_bytes());
        }
        out.extend_from_slice(&self.payload);
    }

    /// Validates header invariants before encoding Section `0x0006` (`RDM1`).
    pub fn try_encode_payload(&self, out: &mut Vec<u8>) -> Result<()> {
        if (self.flags & !NAVMESH_DETAIL_KNOWN_FLAGS) != 0 {
            return Err(L2g2Error::format(format!(
                "RDM1 unsupported flags {:#04x}",
                self.flags
            )));
        }
        if self.descriptors.len() != self.rnm1_poly_count as usize {
            return Err(L2g2Error::format(format!(
                "RDM1 descriptors len {} != rnm1_poly_count {}",
                self.descriptors.len(),
                self.rnm1_poly_count
            )));
        }
        if self.payload.len() > u32::MAX as usize {
            return Err(L2g2Error::format("RDM1 payload length overflows u32"));
        }
        validate_err_bounds(self.terrain_interior_err_u, self.other_max_err_u)?;
        let mut encoded = Vec::with_capacity(self.serialized_bytes());
        self.encode_payload(&mut encoded);
        let _ = Self::decode_payload(&encoded)?;
        out.extend_from_slice(&encoded);
        Ok(())
    }

    /// Strictly decodes and validates Section `0x0006` (`RDM1`): header, flags, finite floats,
    /// contiguous non-overlapping offsets, vertex/triangle counts, and every triangle index.
    pub fn decode_payload(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < NAVMESH_DETAIL_HEADER_LEN {
            return Err(L2g2Error::format(format!(
                "RDM1 payload too short: {} bytes",
                bytes.len()
            )));
        }
        if bytes[0..4] != NAVMESH_DETAIL_MAGIC {
            return Err(L2g2Error::format("RDM1 invalid magic"));
        }
        if bytes[4] != NAVMESH_DETAIL_FORMAT_VERSION {
            return Err(L2g2Error::format(format!(
                "RDM1 unsupported format version {}",
                bytes[4]
            )));
        }
        let flags = bytes[5];
        if (flags & !NAVMESH_DETAIL_KNOWN_FLAGS) != 0 {
            return Err(L2g2Error::format(format!(
                "RDM1 unsupported flags {flags:#04x}"
            )));
        }
        let reserved0 = read_u16(bytes, 6)?;
        if reserved0 != 0 {
            return Err(L2g2Error::format(format!(
                "RDM1 non-zero reserved0: {reserved0}"
            )));
        }
        let rnm1_poly_count = read_u32(bytes, 8)?;
        let rnm1_crc32 = read_u32(bytes, 12)?;
        let terrain_interior_err_u = read_f32(bytes, 16)?;
        let other_max_err_u = read_f32(bytes, 20)?;
        validate_err_bounds(terrain_interior_err_u, other_max_err_u)?;
        let non_empty_poly_count = read_u32(bytes, 24)?;
        let payload_len = read_u32(bytes, 28)? as usize;
        let reserved2 = read_u32(bytes, 32)?;
        if reserved2 != 0 {
            return Err(L2g2Error::format(format!(
                "RDM1 non-zero reserved2: {reserved2}"
            )));
        }

        let desc_bytes = (rnm1_poly_count as usize)
            .checked_mul(DETAIL_DESC_LEN)
            .ok_or_else(|| L2g2Error::format("RDM1 descriptor table overflow"))?;
        let expected_len = NAVMESH_DETAIL_HEADER_LEN
            .checked_add(desc_bytes)
            .and_then(|x| x.checked_add(payload_len))
            .ok_or_else(|| L2g2Error::format("RDM1 length overflow"))?;
        if bytes.len() != expected_len {
            return Err(L2g2Error::format(format!(
                "RDM1 length mismatch: got {} bytes, expected {expected_len}",
                bytes.len()
            )));
        }

        let desc_start = NAVMESH_DETAIL_HEADER_LEN;
        let payload_start = desc_start + desc_bytes;
        let payload = bytes[payload_start..expected_len].to_vec();

        let mut descriptors = Vec::with_capacity(rnm1_poly_count as usize);
        let mut cursor = 0usize;
        let mut non_empty_seen = 0u32;
        for pid in 0..rnm1_poly_count as usize {
            let off = desc_start + pid * DETAIL_DESC_LEN;
            let data_offset = read_u32(bytes, off)?;
            let vert_count = read_u16(bytes, off + 4)?;
            let tri_count = read_u16(bytes, off + 6)?;

            if vert_count == 0 && tri_count == 0 {
                if data_offset != 0 {
                    return Err(L2g2Error::format(format!(
                        "RDM1 empty poly {pid} has non-zero data_offset {data_offset}"
                    )));
                }
            } else {
                if vert_count < 3 || tri_count == 0 {
                    return Err(L2g2Error::format(format!(
                        "RDM1 poly {pid} invalid counts: vert_count={vert_count}, tri_count={tri_count}"
                    )));
                }
                if data_offset as usize != cursor {
                    return Err(L2g2Error::format(format!(
                        "RDM1 poly {pid} data_offset {data_offset} != expected contiguous offset {cursor}"
                    )));
                }
                let entry_len = validate_poly_payload(&payload, cursor, pid, vert_count, tri_count)?;
                cursor = cursor
                    .checked_add(entry_len)
                    .ok_or_else(|| L2g2Error::format("RDM1 cursor overflow"))?;
                non_empty_seen = non_empty_seen
                    .checked_add(1)
                    .ok_or_else(|| L2g2Error::format("RDM1 non_empty_poly_count overflow"))?;
            }
            descriptors.push(DetailPolyDesc {
                data_offset,
                vert_count,
                tri_count,
            });
        }

        if cursor != payload_len {
            return Err(L2g2Error::format(format!(
                "RDM1 payload trailing bytes: parsed {cursor} != declared {payload_len}"
            )));
        }
        if non_empty_seen != non_empty_poly_count {
            return Err(L2g2Error::format(format!(
                "RDM1 non_empty_poly_count mismatch: header={non_empty_poly_count}, actual={non_empty_seen}"
            )));
        }

        Ok(Self {
            flags,
            rnm1_poly_count,
            rnm1_crc32,
            terrain_interior_err_u,
            other_max_err_u,
            non_empty_poly_count,
            descriptors,
            payload,
        })
    }

    /// Verifies that this `RDM1` table matches the paired `RNM1` polygon count and CRC-32.
    pub fn validate_against_rnm1_crc(&self, poly_count: usize, rnm1_crc32: u32) -> Result<()> {
        if self.rnm1_poly_count as usize != poly_count {
            return Err(L2g2Error::format(format!(
                "RDM1 rnm1_poly_count {} != RNM1 poly_count {poly_count}",
                self.rnm1_poly_count
            )));
        }
        if self.rnm1_crc32 != rnm1_crc32 {
            return Err(L2g2Error::CrcMismatch {
                scope: "RDM1->RNM1",
                expected: self.rnm1_crc32,
                actual: rnm1_crc32,
            });
        }
        Ok(())
    }

    /// Verifies that this `RDM1` table matches the paired `RNM1` polygon count and raw payload bytes.
    #[inline]
    pub fn validate_against_rnm1(&self, poly_count: usize, rnm1_bytes: &[u8]) -> Result<()> {
        self.validate_against_rnm1_crc(poly_count, crc32(rnm1_bytes))
    }

    /// Decodes a polygon's detail submesh vertices and local triangles into caller-owned buffers.
    /// Returns `None` if `poly_id` is out of range or flat-omitted.
    pub fn decode_poly_mesh(
        &self,
        poly_id: u32,
        out_verts: &mut Vec<[f32; 3]>,
        out_tris: &mut Vec<[u16; 3]>,
    ) -> Option<DetailPolyHeader> {
        let desc = self.descriptor(poly_id)?;
        if desc.is_empty() {
            return None;
        }
        let off = desc.data_offset as usize;
        let hdr = read_poly_header(&self.payload, off).ok()?;
        let vc = desc.vert_count as usize;
        let tc = desc.tri_count as usize;
        let vert_start = off + DETAIL_POLY_HEADER_LEN;
        let tri_start = vert_start + if hdr.is_exact_f32() { vc * 12 } else { vc * 6 };

        out_verts.clear();
        out_verts.reserve(vc);
        for vi in 0..vc {
            out_verts.push(read_detail_vertex(&self.payload, vert_start, &hdr, vi));
        }

        out_tris.clear();
        out_tris.reserve(tc);
        for ti in 0..tc {
            out_tris.push(read_detail_tri(
                &self.payload,
                tri_start,
                hdr.uses_u16_indices(),
                ti,
            ));
        }
        Some(hdr)
    }

    /// Evaluates exact barycentric Z on `poly_id`'s detail sub-tri containing `(px, py)`.
    ///
    /// Returns `None` for out-of-range or flat-omitted polygons (callers should fall back to
    /// `NavMeshData::poly_z_at_xy`), or if `(px, py)` lies more than `1.0u` outside all
    /// non-degenerate sub-triangles.
    pub fn sample_poly_z_at_xy(&self, poly_id: u32, px: f32, py: f32) -> Option<f32> {
        if !px.is_finite() || !py.is_finite() {
            return None;
        }
        let desc = self.descriptor(poly_id)?;
        if desc.is_empty() {
            return None;
        }
        let off = desc.data_offset as usize;
        let hdr = read_poly_header(&self.payload, off).ok()?;
        if px < hdr.min_x - 1.0
            || px > hdr.max_x + 1.0
            || py < hdr.min_y - 1.0
            || py > hdr.max_y + 1.0
        {
            return None;
        }

        let vc = desc.vert_count as usize;
        let tc = desc.tri_count as usize;
        let vert_start = off + DETAIL_POLY_HEADER_LEN;
        let is_exact = hdr.is_exact_f32();
        let is_u16 = hdr.uses_u16_indices();
        let tri_start = vert_start + if is_exact { vc * 12 } else { vc * 6 };

        let mut best_d2 = BARY_PASS2_MAX_DIST_SQ + 1e-6;
        let mut best_z: Option<f32> = None;

        for ti in 0..tc {
            let [i0, i1, i2] = read_detail_tri(&self.payload, tri_start, is_u16, ti);
            let v0 = read_detail_vertex(&self.payload, vert_start, &hdr, i0 as usize);
            let v1 = read_detail_vertex(&self.payload, vert_start, &hdr, i1 as usize);
            let v2 = read_detail_vertex(&self.payload, vert_start, &hdr, i2 as usize);

            let area = triarea2_xy(v0, v1, v2);
            if area.abs() < TRI_AREA2_EPS {
                continue;
            }
            let inv = area.recip();
            let w0 = triarea2_xy([px, py, 0.0], v1, v2) * inv;
            let w1 = triarea2_xy(v0, [px, py, 0.0], v2) * inv;
            let w2 = 1.0 - w0 - w1;
            if w0 >= -BARY_PASS1_EPS && w1 >= -BARY_PASS1_EPS && w2 >= -BARY_PASS1_EPS {
                return Some(w0 * v0[2] + w1 * v1[2] + w2 * v2[2]);
            }

            let (cw0, cw1, cw2, d2) = closest_barycentric_on_tri_xy(px, py, v0, v1, v2);
            if d2 < best_d2 {
                best_d2 = d2;
                best_z = Some(cw0 * v0[2] + cw1 * v1[2] + cw2 * v2[2]);
            }
        }

        if best_d2 <= BARY_PASS2_MAX_DIST_SQ {
            best_z
        } else {
            None
        }
    }

    /// Drapes a raw UE2 polyline across `RDM1` detail surfaces, snapping waypoints to the
    /// matching layer and inserting interior Z breakpoints wherever surface Z deviates by
    /// more than `max_dev_u` from linear interpolation.
    ///
    /// Samples continuously along each segment at `(nm.cs * 4).clamp(32, 64)` spacing while
    /// tracking layer continuity, then simplifies via iterative Douglas-Peucker so flat
    /// segments emit zero redundant points and S-curve hill/valley segments are never missed.
    pub fn drape_polyline_z(
        &self,
        nm: &NavMeshData,
        waypoints: &[[f32; 3]],
        max_dev_u: f32,
    ) -> Vec<[f32; 3]> {
        if waypoints.is_empty() {
            return Vec::new();
        }
        if !max_dev_u.is_finite() || max_dev_u < 0.0 {
            return waypoints.to_vec();
        }
        let endpoint_tol = f32::from(nm.max_climb).max(20.0) + 20.0;
        let sample_step = (f32::from(nm.cs) * 4.0).clamp(32.0, 64.0);
        let max_step_dz = f32::from(nm.max_climb).max(20.0) + sample_step * 1.25;

        let snapped: Vec<[f32; 3]> = waypoints
            .iter()
            .map(|&wp| {
                let z = find_endpoint_detail_z(nm, self, wp, endpoint_tol).unwrap_or(wp[2]);
                [wp[0], wp[1], z]
            })
            .collect();

        if snapped.len() == 1 {
            return snapped;
        }

        let mut out: Vec<[f32; 3]> = Vec::with_capacity(snapped.len());
        out.push(snapped[0]);

        for seg in snapped.windows(2) {
            let a = seg[0];
            let b = seg[1];
            let dx = b[0] - a[0];
            let dy = b[1] - a[1];
            let horiz = dx.hypot(dy);
            if horiz <= sample_step {
                out.push(b);
                continue;
            }
            let steps = ((horiz / sample_step).ceil() as usize).clamp(1, MAX_DRAPE_SAMPLES_PER_SEG);
            if steps <= 1 {
                out.push(b);
                continue;
            }

            let mut chain: Vec<[f32; 3]> = Vec::with_capacity(steps + 1);
            chain.push(a);
            let mut cur_z = a[2];
            let mut continuous = true;
            for i in 1..steps {
                let t = i as f32 / steps as f32;
                let px = a[0] + dx * t;
                let py = a[1] + dy * t;
                let Some(pid) =
                    nm.find_poly_containing_xy_near_z_with_detail([px, py, cur_z], max_step_dz, Some(self))
                else {
                    continuous = false;
                    break;
                };
                let z = nm.poly_surface_z_at_xy(pid, px, py, Some(self));
                if (z - cur_z).abs() > max_step_dz {
                    continuous = false;
                    break;
                }
                cur_z = z;
                chain.push([px, py, z]);
            }
            if !continuous || (b[2] - cur_z).abs() > max_step_dz {
                out.push(b);
                continue;
            }
            chain.push(b);
            simplify_z_deviation(&chain, max_dev_u, &mut out);
        }

        out
    }

    /// Remaps this `RDM1` table after reachability pruning compacts `RNM1` polygons.
    ///
    /// `old_to_new` must have length `self.rnm1_poly_count()`, and its `Some(new_pid)` values
    /// must form a bijection onto `0..new_poly_count`. `new_rnm1_crc32` must match the final
    /// encoded pruned `RNM1` payload bytes.
    pub fn remap_for_pruning(
        &self,
        old_to_new: &[Option<u32>],
        new_poly_count: u32,
        new_rnm1_crc32: u32,
    ) -> Result<Self> {
        if old_to_new.len() != self.rnm1_poly_count as usize {
            return Err(L2g2Error::format(format!(
                "RDM1 remap old_to_new len {} != rnm1_poly_count {}",
                old_to_new.len(),
                self.rnm1_poly_count
            )));
        }
        let mut new_to_old: Vec<Option<u32>> = vec![None; new_poly_count as usize];
        for (old_pid, &mapped) in old_to_new.iter().enumerate() {
            let Some(new_pid) = mapped else {
                continue;
            };
            let idx = new_pid as usize;
            if idx >= new_to_old.len() {
                return Err(L2g2Error::format(format!(
                    "RDM1 remap target poly {new_pid} >= new_poly_count {new_poly_count}"
                )));
            }
            if new_to_old[idx].is_some() {
                return Err(L2g2Error::format(format!(
                    "RDM1 remap duplicate target poly {new_pid}"
                )));
            }
            new_to_old[idx] = Some(old_pid as u32);
        }
        for (new_pid, slot) in new_to_old.iter().enumerate() {
            if slot.is_none() {
                return Err(L2g2Error::format(format!(
                    "RDM1 remap missing source for new poly {new_pid}"
                )));
            }
        }

        let mut descriptors = Vec::with_capacity(new_poly_count as usize);
        let mut payload = Vec::new();
        let mut non_empty_poly_count = 0u32;
        for slot in new_to_old {
            let old_pid = slot.unwrap() as usize;
            let desc = self.descriptors[old_pid];
            if desc.is_empty() {
                descriptors.push(DetailPolyDesc {
                    data_offset: 0,
                    vert_count: 0,
                    tri_count: 0,
                });
                continue;
            }
            let src_off = desc.data_offset as usize;
            let entry_len = poly_entry_byte_len(&self.payload, src_off, desc.vert_count, desc.tri_count)?;
            let dst_off = u32::try_from(payload.len())
                .map_err(|_| L2g2Error::format("RDM1 remapped payload exceeds u32"))?;
            payload.extend_from_slice(&self.payload[src_off..src_off + entry_len]);
            descriptors.push(DetailPolyDesc {
                data_offset: dst_off,
                vert_count: desc.vert_count,
                tri_count: desc.tri_count,
            });
            non_empty_poly_count += 1;
        }

        Ok(Self {
            flags: self.flags,
            rnm1_poly_count: new_poly_count,
            rnm1_crc32: new_rnm1_crc32,
            terrain_interior_err_u: self.terrain_interior_err_u,
            other_max_err_u: self.other_max_err_u,
            non_empty_poly_count,
            descriptors,
            payload,
        })
    }
}

fn validate_err_bounds(terrain_interior_err_u: f32, other_max_err_u: f32) -> Result<()> {
    if !terrain_interior_err_u.is_finite() || terrain_interior_err_u < 0.0 {
        return Err(L2g2Error::format(format!(
            "RDM1 invalid terrain_interior_err_u={terrain_interior_err_u}"
        )));
    }
    if !other_max_err_u.is_finite() || other_max_err_u < 0.0 {
        return Err(L2g2Error::format(format!(
            "RDM1 invalid other_max_err_u={other_max_err_u}"
        )));
    }
    Ok(())
}

fn read_poly_header(payload: &[u8], off: usize) -> Result<DetailPolyHeader> {
    let end = off
        .checked_add(DETAIL_POLY_HEADER_LEN)
        .ok_or_else(|| L2g2Error::format("RDM1 poly header offset overflow"))?;
    if end > payload.len() {
        return Err(L2g2Error::format(format!(
            "RDM1 unexpected EOF reading poly header at {off}"
        )));
    }
    let sub_flags = payload[off];
    if (sub_flags & !DETAIL_DESC_KNOWN_FLAGS) != 0 {
        return Err(L2g2Error::format(format!(
            "RDM1 unsupported poly sub_flags {sub_flags:#04x} at {off}"
        )));
    }
    let reserved = payload[off + 1];
    if reserved != 0 {
        return Err(L2g2Error::format(format!(
            "RDM1 non-zero poly reserved byte {reserved} at {off}"
        )));
    }
    let min_x = read_f32(payload, off + 2)?;
    let min_y = read_f32(payload, off + 6)?;
    let max_x = read_f32(payload, off + 10)?;
    let max_y = read_f32(payload, off + 14)?;
    let base_z = read_f32(payload, off + 18)?;
    if !min_x.is_finite()
        || !min_y.is_finite()
        || !max_x.is_finite()
        || !max_y.is_finite()
        || !base_z.is_finite()
        || min_x > max_x
        || min_y > max_y
    {
        return Err(L2g2Error::format(format!(
            "RDM1 invalid poly header bbox/base_z at {off}"
        )));
    }
    Ok(DetailPolyHeader {
        sub_flags,
        min_x,
        min_y,
        max_x,
        max_y,
        base_z,
    })
}

fn poly_entry_byte_len(
    payload: &[u8],
    off: usize,
    vert_count: u16,
    tri_count: u16,
) -> Result<usize> {
    let hdr = read_poly_header(payload, off)?;
    let vc = vert_count as usize;
    let tc = tri_count as usize;
    let vert_bytes = if hdr.is_exact_f32() { vc * 12 } else { vc * 6 };
    let tri_bytes = if hdr.uses_u16_indices() { tc * 6 } else { tc * 3 };
    let total = DETAIL_POLY_HEADER_LEN
        .checked_add(vert_bytes)
        .and_then(|x| x.checked_add(tri_bytes))
        .ok_or_else(|| L2g2Error::format("RDM1 poly entry size overflow"))?;
    let end = off
        .checked_add(total)
        .ok_or_else(|| L2g2Error::format("RDM1 poly entry end overflow"))?;
    if end > payload.len() {
        return Err(L2g2Error::format("RDM1 poly entry exceeds payload length"));
    }
    Ok(total)
}

fn validate_poly_payload(
    payload: &[u8],
    off: usize,
    pid: usize,
    vert_count: u16,
    tri_count: u16,
) -> Result<usize> {
    let hdr = read_poly_header(payload, off)?;
    if vert_count > u8::MAX as u16 && !hdr.uses_u16_indices() {
        return Err(L2g2Error::format(format!(
            "RDM1 poly {pid} vert_count={vert_count} > 255 requires DETAIL_DESC_FLAG_U16_INDICES"
        )));
    }
    let total = poly_entry_byte_len(payload, off, vert_count, tri_count)?;
    let vc = vert_count as usize;
    let tc = tri_count as usize;
    let vert_start = off + DETAIL_POLY_HEADER_LEN;
    let is_exact = hdr.is_exact_f32();
    let is_u16 = hdr.uses_u16_indices();
    let tri_start = vert_start + if is_exact { vc * 12 } else { vc * 6 };

    if is_exact {
        for vi in 0..vc {
            let vo = vert_start + vi * 12;
            let x = read_f32(payload, vo)?;
            let y = read_f32(payload, vo + 4)?;
            let z = read_f32(payload, vo + 8)?;
            if !x.is_finite() || !y.is_finite() || !z.is_finite() {
                return Err(L2g2Error::format(format!(
                    "RDM1 poly {pid} exact vertex {vi} is non-finite"
                )));
            }
        }
    }

    for ti in 0..tc {
        let tri = read_detail_tri(payload, tri_start, is_u16, ti);
        for idx in tri {
            if idx >= vert_count {
                return Err(L2g2Error::format(format!(
                    "RDM1 poly {pid} triangle {ti} index {idx} >= vert_count {vert_count}"
                )));
            }
        }
    }

    Ok(total)
}

#[inline]
fn read_detail_vertex(
    payload: &[u8],
    vert_start: usize,
    hdr: &DetailPolyHeader,
    vi: usize,
) -> [f32; 3] {
    if hdr.is_exact_f32() {
        let vo = vert_start + vi * 12;
        [
            f32::from_le_bytes([
                payload[vo],
                payload[vo + 1],
                payload[vo + 2],
                payload[vo + 3],
            ]),
            f32::from_le_bytes([
                payload[vo + 4],
                payload[vo + 5],
                payload[vo + 6],
                payload[vo + 7],
            ]),
            f32::from_le_bytes([
                payload[vo + 8],
                payload[vo + 9],
                payload[vo + 10],
                payload[vo + 11],
            ]),
        ]
    } else {
        let vo = vert_start + vi * 6;
        let qx = u16::from_le_bytes([payload[vo], payload[vo + 1]]);
        let qy = u16::from_le_bytes([payload[vo + 2], payload[vo + 3]]);
        let qz = i16::from_le_bytes([payload[vo + 4], payload[vo + 5]]);
        let x = hdr.min_x + (f32::from(qx) / 65535.0) * (hdr.max_x - hdr.min_x);
        let y = hdr.min_y + (f32::from(qy) / 65535.0) * (hdr.max_y - hdr.min_y);
        let z = hdr.base_z + f32::from(qz) * DETAIL_Z_QUANT_STEP_U;
        [x, y, z]
    }
}

#[inline]
fn read_detail_tri(payload: &[u8], tri_start: usize, is_u16: bool, ti: usize) -> [u16; 3] {
    if is_u16 {
        let to = tri_start + ti * 6;
        [
            u16::from_le_bytes([payload[to], payload[to + 1]]),
            u16::from_le_bytes([payload[to + 2], payload[to + 3]]),
            u16::from_le_bytes([payload[to + 4], payload[to + 5]]),
        ]
    } else {
        let to = tri_start + ti * 3;
        [
            u16::from(payload[to]),
            u16::from(payload[to + 1]),
            u16::from(payload[to + 2]),
        ]
    }
}

#[inline]
fn triarea2_xy(a: [f32; 3], b: [f32; 3], c: [f32; 3]) -> f32 {
    (b[0] - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (b[1] - a[1])
}

/// Closest point in XY on triangle `(a, b, c)`, returning `(w0, w1, w2, dist_sq)`.
/// Uses `f64` intermediates and guarded denominators to prevent cancellation or `NaN`/`inf`
/// on large skinny triangles.
fn closest_barycentric_on_tri_xy(
    px: f32,
    py: f32,
    a: [f32; 3],
    b: [f32; 3],
    c: [f32; 3],
) -> (f32, f32, f32, f32) {
    let px = f64::from(px);
    let py = f64::from(py);
    let ax = f64::from(a[0]);
    let ay = f64::from(a[1]);
    let bx = f64::from(b[0]);
    let by = f64::from(b[1]);
    let cx = f64::from(c[0]);
    let cy = f64::from(c[1]);

    let abx = bx - ax;
    let aby = by - ay;
    let acx = cx - ax;
    let acy = cy - ay;
    let apx = px - ax;
    let apy = py - ay;
    let d1 = abx * apx + aby * apy;
    let d2 = acx * apx + acy * apy;
    if d1 <= 0.0 && d2 <= 0.0 {
        return (1.0, 0.0, 0.0, (apx * apx + apy * apy) as f32);
    }

    let bpx = px - bx;
    let bpy = py - by;
    let d3 = abx * bpx + aby * bpy;
    let d4 = acx * bpx + acy * bpy;
    if d3 >= 0.0 && d4 <= d3 {
        return (0.0, 1.0, 0.0, (bpx * bpx + bpy * bpy) as f32);
    }

    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        let edge_den = d1 - d3;
        if edge_den > 1e-18 && edge_den.is_finite() {
            let v = d1 / edge_den;
            let qx = ax + v * abx - px;
            let qy = ay + v * aby - py;
            return ((1.0 - v) as f32, v as f32, 0.0, (qx * qx + qy * qy) as f32);
        }
    }

    let cpx = px - cx;
    let cpy = py - cy;
    let d5 = abx * cpx + aby * cpy;
    let d6 = acx * cpx + acy * cpy;
    if d6 >= 0.0 && d5 <= d6 {
        return (0.0, 0.0, 1.0, (cpx * cpx + cpy * cpy) as f32);
    }

    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        let edge_den = d2 - d6;
        if edge_den > 1e-18 && edge_den.is_finite() {
            let w = d2 / edge_den;
            let qx = ax + w * acx - px;
            let qy = ay + w * acy - py;
            return ((1.0 - w) as f32, 0.0, w as f32, (qx * qx + qy * qy) as f32);
        }
    }

    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
        let edge_den = (d4 - d3) + (d5 - d6);
        if edge_den > 1e-18 && edge_den.is_finite() {
            let w = (d4 - d3) / edge_den;
            let qx = bx + w * (cx - bx) - px;
            let qy = by + w * (cy - by) - py;
            return (0.0, (1.0 - w) as f32, w as f32, (qx * qx + qy * qy) as f32);
        }
    }

    let denom_sum = va + vb + vc;
    if !denom_sum.is_finite() || denom_sum <= 1e-18 {
        let d0 = apx * apx + apy * apy;
        let d1v = bpx * bpx + bpy * bpy;
        let d2v = cpx * cpx + cpy * cpy;
        return if d0 <= d1v && d0 <= d2v {
            (1.0, 0.0, 0.0, d0 as f32)
        } else if d1v <= d2v {
            (0.0, 1.0, 0.0, d1v as f32)
        } else {
            (0.0, 0.0, 1.0, d2v as f32)
        };
    }
    let denom = 1.0 / denom_sum;
    let v = vb * denom;
    let w = vc * denom;
    ((1.0 - v - w) as f32, v as f32, w as f32, 0.0)
}

fn find_endpoint_detail_z(
    nm: &NavMeshData,
    detail: &NavMeshDetail,
    wp: [f32; 3],
    z_tol: f32,
) -> Option<f32> {
    if nm.poly_meta.is_empty() || nm.spatial_grid_side == 0 {
        return None;
    }
    let (ox, oy) = nm.region_origin();
    let grid_side = nm.spatial_grid_side as i32;
    let cell_world = REGION_WORLD_SIZE as f32 / grid_side as f32;
    let gx = ((wp[0] - ox) / cell_world).floor() as i32;
    let gy = ((wp[1] - oy) / cell_world).floor() as i32;
    if gx < 0 || gx >= grid_side || gy < 0 || gy >= grid_side {
        return None;
    }
    let cell = (gx as usize) * (grid_side as usize) + (gy as usize);
    let a = nm.spatial_offsets[cell] as usize;
    let b = nm.spatial_offsets[cell + 1] as usize;

    let mut best_detail: Option<(f32, f32)> = None;
    let mut best_coarse: Option<(f32, f32)> = None;
    for &pid in &nm.spatial_polys[a..b] {
        if !nm.point_in_poly_xy(pid, wp[0], wp[1]) {
            continue;
        }
        let dz_surface = nm.poly_surface_z_at_xy(pid, wp[0], wp[1], Some(detail));
        let dd = (dz_surface - wp[2]).abs();
        if dd <= z_tol && best_detail.is_none_or(|(bd, _)| dd < bd) {
            best_detail = Some((dd, dz_surface));
        }
        let cz = nm.poly_z_at_xy(pid, wp[0], wp[1]);
        let cd = (cz - wp[2]).abs();
        if cd <= z_tol && best_coarse.is_none_or(|(bd, _)| cd < bd) {
            best_coarse = Some((cd, dz_surface));
        }
    }
    best_detail.or(best_coarse).map(|(_, z)| z)
}

/// Iterative Douglas-Peucker keeping `chain[1..]` breakpoints where `|z - lerp_z(t)| > max_dev_u`.
/// Assumes `chain[0]` has already been pushed to `out`.
fn simplify_z_deviation(chain: &[[f32; 3]], max_dev_u: f32, out: &mut Vec<[f32; 3]>) {
    let n = chain.len();
    if n <= 2 {
        if n == 2 {
            out.push(chain[1]);
        }
        return;
    }
    let mut keep = vec![false; n];
    keep[0] = true;
    keep[n - 1] = true;
    let mut stack = vec![(0usize, n - 1)];

    while let Some((lo, hi)) = stack.pop() {
        if hi <= lo + 1 {
            continue;
        }
        let a = chain[lo];
        let b = chain[hi];
        let dx = b[0] - a[0];
        let dy = b[1] - a[1];
        let len2 = dx * dx + dy * dy;
        let mut max_idx = lo;
        let mut max_err = max_dev_u;

        for (i, &p) in chain.iter().enumerate().take(hi).skip(lo + 1) {
            let t = if len2 > 1e-8 {
                (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / len2).clamp(0.0, 1.0)
            } else {
                (i - lo) as f32 / (hi - lo) as f32
            };
            let lin_z = a[2] + (b[2] - a[2]) * t;
            let err = (p[2] - lin_z).abs();
            if err > max_err {
                max_err = err;
                max_idx = i;
            }
        }
        if max_idx != lo {
            keep[max_idx] = true;
            stack.push((max_idx, hi));
            stack.push((lo, max_idx));
        }
    }

    for i in 1..n {
        if keep[i] {
            out.push(chain[i]);
        }
    }
}
