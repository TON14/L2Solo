//! Zero-dependency pure-safe-Rust runtime representation, `RWV1` codec, and
//! query engine for `L2G2` Section `0x0004` (`WATER_VOLUMES`, optional, `RawUe2`).

use crate::error::{L2g2Error, Result};
use crate::types::{read_f32, read_u32};

/// Payload magic for `L2G2` Section `0x0004` (`WATER_VOLUMES`).
pub const WATER_MAGIC: [u8; 4] = *b"RWV1";
/// `RWV1` format version byte. Kept at `1` for backward compatibility with legacy `flags=0`
/// packs; the v2 [`WaterKind`] extension is gated by [`WATER_FLAG_HAS_KIND`] in header byte `7`.
pub const WATER_FORMAT_VERSION: u8 = 1;
pub const WATER_HEADER_LEN: usize = 16;

/// `RWV1` header `flags` bit 0 (byte offset `7`): v2 extension indicating each record's
/// `rec_res0` byte (`off + 25`) stores a [`WaterKind`] discriminant (`0..=4`).
pub const WATER_FLAG_HAS_KIND: u8 = 1 << 0;
/// Known `RWV1` header flag bits.
pub const WATER_KNOWN_FLAGS: u8 = WATER_FLAG_HAS_KIND;

/// Semantic water body kind stored in `RWV1` per-record byte `rec_res0` (`off + 25`)
/// when [`WATER_FLAG_HAS_KIND`] is set in header byte `7`.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum WaterKind {
    #[default]
    Unknown = 0,
    Sea = 1,
    River = 2,
    Lake = 3,
    Pool = 4,
}

impl WaterKind {
    /// Decodes a `WaterKind` discriminant (`0..=4`), returning an error for values `> 4`.
    #[inline]
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Self::Unknown),
            1 => Ok(Self::Sea),
            2 => Ok(Self::River),
            3 => Ok(Self::Lake),
            4 => Ok(Self::Pool),
            other => Err(L2g2Error::format(format!(
                "WATER_VOLUMES invalid WaterKind {other} (expected 0..=4)"
            ))),
        }
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Sea => "sea",
            Self::River => "river",
            Self::Lake => "lake",
            Self::Pool => "pool",
        }
    }

    #[inline]
    pub const fn name(self) -> &'static str {
        self.as_str()
    }
}

/// Per-volume shape discriminator: flat or single-plane-top convex XY prism (`ConvexPrism`).
pub const WATER_SHAPE_CONVEX_PRISM: u8 = 0;
/// Per-volume shape discriminator: arbitrary closed 3D triangulated solid (`SlopedTriSolid`).
pub const WATER_SHAPE_SLOPED_TRI_SOLID: u8 = 1;

/// Plane flatness tolerance in raw UE2 units when classifying a `WaterVolume` as `ConvexPrism`.
pub const FLATNESS_EPS_U: f32 = 0.05;

/// Deduplication tolerance in raw UE2 units for `SlopedTriSolid` 3D vertices.
pub const WATER_VERT_DEDUP_EPS_U: f32 = 1e-4;

/// Default vertical tolerance above a water volume's surface accepted when
/// resolving surface-swim clicks (`+1u..=+16u`). Strict containment methods
/// ([`WaterVolumeRecord::sample_at`], [`WaterVolumesData::water_volume_at`])
/// keep zero band so drowning checks, flying wyverns, and elevated docks remain strict.
pub const WATER_SURFACE_BAND_Z: f32 = 16.0;

/// Water depth threshold (UE2 units) separating shallow wading (`<= 48.0`) from
/// swimming (`> 48.0`).
pub const SWIM_DEPTH_THRESHOLD: f32 = 48.0;

const QUERY_EPS: f32 = 1e-4;
const Z_HIT_DEDUP_EPS: f32 = 0.05;
const MAX_WATER_VOLUMES: usize = 65_536;
const MAX_PRISM_VERTS: usize = 4_096;
const MAX_SOLID_VERTS: usize = 65_536;
const MAX_SOLID_TRIS: usize = 131_072;

/// Shape payload of a single `RWV1` water volume in raw UE2 world space.
#[derive(Clone, Debug, PartialEq)]
pub enum WaterVolumeShape {
    /// Convex XY footprint prism with floor at `aabb.min[2]` and a flat or single-plane top:
    /// `surface_z(x, y) = z_ref + slope_x * (x - aabb.min[0]) + slope_y * (y - aabb.min[1])`.
    ConvexPrism {
        z_ref: f32,
        slope_x: f32,
        slope_y: f32,
        verts_xy: Vec<[f32; 2]>,
    },
    /// Closed triangulated 3D solid (vertices deduplicated with `eps = 1e-4` by builders).
    SlopedTriSolid {
        vertices: Vec<[f32; 3]>,
        indices: Vec<[u32; 3]>,
    },
}

/// Single `RWV1` water volume entry in raw UE2 coordinates.
#[derive(Clone, Debug, PartialEq)]
pub struct WaterVolumeRecord {
    pub min: [f32; 3],
    pub max: [f32; 3],
    pub kind: WaterKind,
    pub shape: WaterVolumeShape,
}

impl WaterVolumeRecord {
    /// Evaluates whether raw UE2 point `(x, y, z_raw)` lies strictly inside this
    /// volume, returning `Some((bottom_raw, surface_raw))` when contained.
    #[inline]
    pub fn sample_at(&self, x: f32, y: f32, z_raw: f32) -> Option<(f32, f32)> {
        self.sample_at_with_band(x, y, z_raw, 0.0)
    }

    /// Evaluates whether raw UE2 point `(x, y, z_raw)` lies inside this volume or
    /// within `surface_band` units above its local top surface (e.g. [`WATER_SURFACE_BAND_Z`]),
    /// returning `Some((bottom_raw, surface_raw))` with the actual water surface Z.
    /// Non-finite or negative `surface_band` values are treated as `0.0`.
    pub fn sample_at_with_band(
        &self,
        x: f32,
        y: f32,
        z_raw: f32,
        surface_band: f32,
    ) -> Option<(f32, f32)> {
        if !x.is_finite() || !y.is_finite() || !z_raw.is_finite() {
            return None;
        }
        let band = sanitize_surface_band(surface_band);
        if x < self.min[0] - QUERY_EPS
            || x > self.max[0] + QUERY_EPS
            || y < self.min[1] - QUERY_EPS
            || y > self.max[1] + QUERY_EPS
            || z_raw < self.min[2] - QUERY_EPS
            || z_raw > self.max[2] + band + QUERY_EPS
        {
            return None;
        }
        match &self.shape {
            WaterVolumeShape::ConvexPrism {
                z_ref,
                slope_x,
                slope_y,
                verts_xy,
            } => {
                if !point_in_convex_poly_xy(verts_xy, x, y) {
                    return None;
                }
                let raw_surface =
                    *z_ref + *slope_x * (x - self.min[0]) + *slope_y * (y - self.min[1]);
                let surface = raw_surface.clamp(self.min[2], self.max[2]);
                if z_raw >= self.min[2] - QUERY_EPS && z_raw <= surface + band + QUERY_EPS {
                    Some((self.min[2], surface))
                } else {
                    None
                }
            }
            WaterVolumeShape::SlopedTriSolid { vertices, indices } => {
                sample_sloped_tri_solid_with_band(vertices, indices, x, y, z_raw, band)
            }
        }
    }

    /// Exact serialized byte length of this record inside an `RWV1` payload.
    pub fn serialized_bytes(&self) -> usize {
        // 24 B AABB + 4 B shape tag/reserved
        let base = 24 + 4;
        match &self.shape {
            WaterVolumeShape::ConvexPrism { verts_xy, .. } => base + 16 + verts_xy.len() * 8,
            WaterVolumeShape::SlopedTriSolid { vertices, indices } => {
                base + 8 + vertices.len() * 12 + indices.len() * 12
            }
        }
    }

    fn validate(&self, idx: usize) -> Result<()> {
        for a in 0..3 {
            if !self.min[a].is_finite() || !self.max[a].is_finite() || self.min[a] > self.max[a] {
                return Err(L2g2Error::format(format!(
                    "WATER_VOLUMES[{idx}] invalid AABB on axis {a}: [{}, {}]",
                    self.min[a], self.max[a]
                )));
            }
        }
        match &self.shape {
            WaterVolumeShape::ConvexPrism {
                z_ref,
                slope_x,
                slope_y,
                verts_xy,
            } => {
                if !z_ref.is_finite() || !slope_x.is_finite() || !slope_y.is_finite() {
                    return Err(L2g2Error::format(format!(
                        "WATER_VOLUMES[{idx}] non-finite ConvexPrism plane parameters"
                    )));
                }
                if verts_xy.len() < 3 || verts_xy.len() > MAX_PRISM_VERTS {
                    return Err(L2g2Error::format(format!(
                        "WATER_VOLUMES[{idx}] invalid ConvexPrism vert_count={}",
                        verts_xy.len()
                    )));
                }
                for (vi, v) in verts_xy.iter().enumerate() {
                    if !v[0].is_finite() || !v[1].is_finite() {
                        return Err(L2g2Error::format(format!(
                            "WATER_VOLUMES[{idx}] non-finite ConvexPrism vertex {vi}"
                        )));
                    }
                }
            }
            WaterVolumeShape::SlopedTriSolid { vertices, indices } => {
                if vertices.len() < 3 || vertices.len() > MAX_SOLID_VERTS {
                    return Err(L2g2Error::format(format!(
                        "WATER_VOLUMES[{idx}] invalid SlopedTriSolid vert_count={}",
                        vertices.len()
                    )));
                }
                if indices.is_empty() || indices.len() > MAX_SOLID_TRIS {
                    return Err(L2g2Error::format(format!(
                        "WATER_VOLUMES[{idx}] invalid SlopedTriSolid tri_count={}",
                        indices.len()
                    )));
                }
                for (vi, v) in vertices.iter().enumerate() {
                    if !v[0].is_finite() || !v[1].is_finite() || !v[2].is_finite() {
                        return Err(L2g2Error::format(format!(
                            "WATER_VOLUMES[{idx}] non-finite SlopedTriSolid vertex {vi}"
                        )));
                    }
                }
                for (ti, tri) in indices.iter().enumerate() {
                    for &vi in tri {
                        if vi as usize >= vertices.len() {
                            return Err(L2g2Error::format(format!(
                                "WATER_VOLUMES[{idx}] SlopedTriSolid tri {ti} index {vi} >= {}",
                                vertices.len()
                            )));
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// Runtime decoded representation of optional `L2G2` Section `0x0004` (`RWV1`).
#[derive(Clone, Debug, PartialEq)]
pub struct WaterVolumesData {
    pub rx: u8,
    pub ry: u8,
    pub flags: u8,
    pub volumes: Vec<WaterVolumeRecord>,
}

impl WaterVolumesData {
    /// Creates an empty `RWV1` container for region `(rx, ry)`.
    pub fn empty(rx: u8, ry: u8) -> Self {
        Self {
            rx,
            ry,
            flags: 0,
            volumes: Vec::new(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.volumes.is_empty()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.volumes.len()
    }

    /// Returns `true` when [`WATER_FLAG_HAS_KIND`] (header `flags` bit 0) is set.
    #[inline]
    pub const fn has_kind(&self) -> bool {
        (self.flags & WATER_FLAG_HAS_KIND) != 0
    }

    /// Returns volume counts indexed by `WaterKind as usize` (`0..=4`).
    /// Legacy `flags=0` containers attribute all volumes to [`WaterKind::Unknown`].
    pub fn kind_counts(&self) -> [usize; 5] {
        let mut counts = [0usize; 5];
        if !self.has_kind() {
            counts[WaterKind::Unknown.as_u8() as usize] = self.volumes.len();
            return counts;
        }
        for vol in &self.volumes {
            counts[vol.kind.as_u8() as usize] += 1;
        }
        counts
    }

    /// Exact serialized payload byte length.
    pub fn serialized_bytes(&self) -> usize {
        WATER_HEADER_LEN
            + self
                .volumes
                .iter()
                .map(WaterVolumeRecord::serialized_bytes)
                .sum::<usize>()
    }

    /// Approximate heap + struct memory footprint in bytes.
    pub fn ram_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<Self>()
            + self.volumes.capacity() * std::mem::size_of::<WaterVolumeRecord>();
        for v in &self.volumes {
            match &v.shape {
                WaterVolumeShape::ConvexPrism { verts_xy, .. } => {
                    bytes += verts_xy.capacity() * std::mem::size_of::<[f32; 2]>();
                }
                WaterVolumeShape::SlopedTriSolid { vertices, indices } => {
                    bytes += vertices.capacity() * std::mem::size_of::<[f32; 3]>();
                    bytes += indices.capacity() * std::mem::size_of::<[u32; 3]>();
                }
            }
        }
        bytes
    }

    /// Queries the winning water volume strictly containing raw UE2 point `(x, y, z_raw)`.
    ///
    /// Tie-break order when multiple volumes overlap:
    /// 1. `max_z` descending (highest volume AABB top wins)
    /// 2. `min_z` ascending (deepest volume AABB bottom wins)
    /// 3. Encoder order (earlier record index wins)
    ///
    /// Returns `Some((bottom_raw, surface_raw))`.
    #[inline]
    pub fn water_volume_at(&self, x: f32, y: f32, z_raw: f32) -> Option<(f32, f32)> {
        self.water_volume_at_with_band(x, y, z_raw, 0.0)
    }

    /// Queries the winning water volume containing raw UE2 point `(x, y, z_raw)` or
    /// within `surface_band` units above its local top surface (e.g. [`WATER_SURFACE_BAND_Z`]).
    ///
    /// Uses the same tie-break order as [`Self::water_volume_at`] and always returns
    /// the true `surface_raw` (never expanded by `surface_band`). Non-finite or
    /// negative `surface_band` values are treated as `0.0`.
    pub fn water_volume_at_with_band(
        &self,
        x: f32,
        y: f32,
        z_raw: f32,
        surface_band: f32,
    ) -> Option<(f32, f32)> {
        self.winning_volume_at_with_band(x, y, z_raw, surface_band)
            .map(|(_, bottom, surface)| (bottom, surface))
    }

    /// Returns the [`WaterKind`] of the winning water volume strictly containing raw UE2
    /// point `(x, y, z_raw)` using the exact same tie-break order as [`Self::water_volume_at`].
    /// Legacy `flags=0` containers return `Some(WaterKind::Unknown)` on a hit.
    #[inline]
    pub fn water_volume_kind_at(&self, x: f32, y: f32, z_raw: f32) -> Option<WaterKind> {
        let (vol, _, _) = self.winning_volume_at_with_band(x, y, z_raw, 0.0)?;
        Some(if self.has_kind() {
            vol.kind
        } else {
            WaterKind::Unknown
        })
    }

    fn winning_volume_at_with_band(
        &self,
        x: f32,
        y: f32,
        z_raw: f32,
        surface_band: f32,
    ) -> Option<(&WaterVolumeRecord, f32, f32)> {
        let band = sanitize_surface_band(surface_band);
        let mut best: Option<(&WaterVolumeRecord, f32, f32)> = None;
        for vol in &self.volumes {
            let Some((bottom, surface)) = vol.sample_at_with_band(x, y, z_raw, band) else {
                continue;
            };
            let replace = match best {
                None => true,
                Some((b_vol, _, _)) => {
                    vol.max[2] > b_vol.max[2]
                        || (vol.max[2] == b_vol.max[2] && vol.min[2] < b_vol.min[2])
                }
            };
            if replace {
                best = Some((vol, bottom, surface));
            }
        }
        best
    }

    /// Sorts `self.volumes` into canonical tie-break order (`max_z desc, min_z asc, stable order`).
    pub fn sort_canonical(&mut self) {
        self.volumes.sort_by(|a, b| {
            b.max[2]
                .total_cmp(&a.max[2])
                .then_with(|| a.min[2].total_cmp(&b.min[2]))
        });
    }

    /// Encodes this `RWV1` section payload into `out`.
    pub fn encode_payload(&self, out: &mut Vec<u8>) {
        out.reserve(self.serialized_bytes());
        out.extend_from_slice(&WATER_MAGIC);
        out.push(WATER_FORMAT_VERSION);
        out.push(self.rx);
        out.push(self.ry);
        out.push(self.flags);
        out.extend_from_slice(&(self.volumes.len() as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());

        let has_kind = self.has_kind();
        for vol in &self.volumes {
            for c in vol.min {
                out.extend_from_slice(&c.to_le_bytes());
            }
            for c in vol.max {
                out.extend_from_slice(&c.to_le_bytes());
            }
            let kind_byte = if has_kind { vol.kind.as_u8() } else { 0 };
            match &vol.shape {
                WaterVolumeShape::ConvexPrism {
                    z_ref,
                    slope_x,
                    slope_y,
                    verts_xy,
                } => {
                    out.push(WATER_SHAPE_CONVEX_PRISM);
                    out.push(kind_byte);
                    out.extend_from_slice(&0u16.to_le_bytes());
                    out.extend_from_slice(&z_ref.to_le_bytes());
                    out.extend_from_slice(&slope_x.to_le_bytes());
                    out.extend_from_slice(&slope_y.to_le_bytes());
                    out.extend_from_slice(&(verts_xy.len() as u32).to_le_bytes());
                    for v in verts_xy {
                        out.extend_from_slice(&v[0].to_le_bytes());
                        out.extend_from_slice(&v[1].to_le_bytes());
                    }
                }
                WaterVolumeShape::SlopedTriSolid { vertices, indices } => {
                    out.push(WATER_SHAPE_SLOPED_TRI_SOLID);
                    out.push(kind_byte);
                    out.extend_from_slice(&0u16.to_le_bytes());
                    out.extend_from_slice(&(vertices.len() as u32).to_le_bytes());
                    out.extend_from_slice(&(indices.len() as u32).to_le_bytes());
                    for v in vertices {
                        out.extend_from_slice(&v[0].to_le_bytes());
                        out.extend_from_slice(&v[1].to_le_bytes());
                        out.extend_from_slice(&v[2].to_le_bytes());
                    }
                    for tri in indices {
                        out.extend_from_slice(&tri[0].to_le_bytes());
                        out.extend_from_slice(&tri[1].to_le_bytes());
                        out.extend_from_slice(&tri[2].to_le_bytes());
                    }
                }
            }
        }
    }

    /// Validates invariants and encodes this `RWV1` payload.
    pub fn try_encode_payload(&self, out: &mut Vec<u8>) -> Result<()> {
        if (self.flags & !WATER_KNOWN_FLAGS) != 0 {
            return Err(L2g2Error::format(format!(
                "WATER_VOLUMES unsupported flags {:#04x}",
                self.flags
            )));
        }
        if self.volumes.len() > MAX_WATER_VOLUMES {
            return Err(L2g2Error::format(format!(
                "WATER_VOLUMES count {} exceeds limit {MAX_WATER_VOLUMES}",
                self.volumes.len()
            )));
        }
        let has_kind = self.has_kind();
        for (i, v) in self.volumes.iter().enumerate() {
            if !has_kind && v.kind != WaterKind::Unknown {
                return Err(L2g2Error::format(format!(
                    "WATER_VOLUMES[{i}] non-Unknown WaterKind {:?} requires WATER_FLAG_HAS_KIND",
                    v.kind
                )));
            }
            v.validate(i)?;
        }
        self.encode_payload(out);
        Ok(())
    }

    /// Strictly decodes and validates an `RWV1` (`0x0004`) payload.
    pub fn decode_payload(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < WATER_HEADER_LEN {
            return Err(L2g2Error::format(format!(
                "WATER_VOLUMES payload too short: {} bytes",
                bytes.len()
            )));
        }
        if bytes[0..4] != WATER_MAGIC {
            return Err(L2g2Error::format("WATER_VOLUMES invalid magic"));
        }
        if bytes[4] != WATER_FORMAT_VERSION {
            return Err(L2g2Error::format(format!(
                "WATER_VOLUMES unsupported format version {}",
                bytes[4]
            )));
        }
        let rx = bytes[5];
        let ry = bytes[6];
        let flags = bytes[7];
        if (flags & !WATER_KNOWN_FLAGS) != 0 {
            return Err(L2g2Error::format(format!(
                "WATER_VOLUMES unknown flags {flags:#04x}"
            )));
        }
        let has_kind = (flags & WATER_FLAG_HAS_KIND) != 0;
        let volume_count = read_u32(bytes, 8)? as usize;
        if volume_count > MAX_WATER_VOLUMES {
            return Err(L2g2Error::format(format!(
                "WATER_VOLUMES count {volume_count} exceeds limit {MAX_WATER_VOLUMES}"
            )));
        }
        let reserved = read_u32(bytes, 12)?;
        if reserved != 0 {
            return Err(L2g2Error::format(format!(
                "WATER_VOLUMES non-zero reserved header field: {reserved}"
            )));
        }

        let mut off = WATER_HEADER_LEN;
        let mut volumes = Vec::with_capacity(volume_count.min(256));
        for i in 0..volume_count {
            if off.checked_add(28).is_none_or(|e| e > bytes.len()) {
                return Err(L2g2Error::format(format!(
                    "WATER_VOLUMES[{i}] truncated record header"
                )));
            }
            let min = [
                read_f32(bytes, off)?,
                read_f32(bytes, off + 4)?,
                read_f32(bytes, off + 8)?,
            ];
            let max = [
                read_f32(bytes, off + 12)?,
                read_f32(bytes, off + 16)?,
                read_f32(bytes, off + 20)?,
            ];
            let shape_kind = bytes[off + 24];
            let rec_res0 = bytes[off + 25];
            let rec_res1 = u16::from_le_bytes([bytes[off + 26], bytes[off + 27]]);
            off += 28;
            if rec_res1 != 0 {
                return Err(L2g2Error::format(format!(
                    "WATER_VOLUMES[{i}] non-zero record reserved bytes"
                )));
            }
            let kind = if has_kind {
                WaterKind::from_u8(rec_res0)?
            } else {
                if rec_res0 != 0 {
                    return Err(L2g2Error::format(format!(
                        "WATER_VOLUMES[{i}] non-zero record reserved bytes"
                    )));
                }
                WaterKind::Unknown
            };

            let shape = match shape_kind {
                WATER_SHAPE_CONVEX_PRISM => {
                    if off.checked_add(16).is_none_or(|e| e > bytes.len()) {
                        return Err(L2g2Error::format(format!(
                            "WATER_VOLUMES[{i}] truncated ConvexPrism header"
                        )));
                    }
                    let z_ref = read_f32(bytes, off)?;
                    let slope_x = read_f32(bytes, off + 4)?;
                    let slope_y = read_f32(bytes, off + 8)?;
                    let vert_count = read_u32(bytes, off + 12)? as usize;
                    off += 16;
                    if !(3..=MAX_PRISM_VERTS).contains(&vert_count) {
                        return Err(L2g2Error::format(format!(
                            "WATER_VOLUMES[{i}] invalid ConvexPrism vert_count={vert_count}"
                        )));
                    }
                    let vbytes = vert_count
                        .checked_mul(8)
                        .ok_or_else(|| L2g2Error::format("WATER_VOLUMES vert overflow"))?;
                    if off.checked_add(vbytes).is_none_or(|e| e > bytes.len()) {
                        return Err(L2g2Error::format(format!(
                            "WATER_VOLUMES[{i}] truncated ConvexPrism vertices"
                        )));
                    }
                    let mut verts_xy = Vec::with_capacity(vert_count);
                    for _ in 0..vert_count {
                        verts_xy.push([read_f32(bytes, off)?, read_f32(bytes, off + 4)?]);
                        off += 8;
                    }
                    WaterVolumeShape::ConvexPrism {
                        z_ref,
                        slope_x,
                        slope_y,
                        verts_xy,
                    }
                }
                WATER_SHAPE_SLOPED_TRI_SOLID => {
                    if off.checked_add(8).is_none_or(|e| e > bytes.len()) {
                        return Err(L2g2Error::format(format!(
                            "WATER_VOLUMES[{i}] truncated SlopedTriSolid header"
                        )));
                    }
                    let vert_count = read_u32(bytes, off)? as usize;
                    let tri_count = read_u32(bytes, off + 4)? as usize;
                    off += 8;
                    if !(3..=MAX_SOLID_VERTS).contains(&vert_count) {
                        return Err(L2g2Error::format(format!(
                            "WATER_VOLUMES[{i}] invalid SlopedTriSolid vert_count={vert_count}"
                        )));
                    }
                    if tri_count == 0 || tri_count > MAX_SOLID_TRIS {
                        return Err(L2g2Error::format(format!(
                            "WATER_VOLUMES[{i}] invalid SlopedTriSolid tri_count={tri_count}"
                        )));
                    }
                    let vbytes = vert_count
                        .checked_mul(12)
                        .ok_or_else(|| L2g2Error::format("WATER_VOLUMES solid vert overflow"))?;
                    let ibytes = tri_count
                        .checked_mul(12)
                        .ok_or_else(|| L2g2Error::format("WATER_VOLUMES solid tri overflow"))?;
                    let total = vbytes
                        .checked_add(ibytes)
                        .ok_or_else(|| L2g2Error::format("WATER_VOLUMES solid size overflow"))?;
                    if off.checked_add(total).is_none_or(|e| e > bytes.len()) {
                        return Err(L2g2Error::format(format!(
                            "WATER_VOLUMES[{i}] truncated SlopedTriSolid data"
                        )));
                    }
                    let mut vertices = Vec::with_capacity(vert_count);
                    for _ in 0..vert_count {
                        vertices.push([
                            read_f32(bytes, off)?,
                            read_f32(bytes, off + 4)?,
                            read_f32(bytes, off + 8)?,
                        ]);
                        off += 12;
                    }
                    let mut indices = Vec::with_capacity(tri_count);
                    for _ in 0..tri_count {
                        indices.push([
                            read_u32(bytes, off)?,
                            read_u32(bytes, off + 4)?,
                            read_u32(bytes, off + 8)?,
                        ]);
                        off += 12;
                    }
                    WaterVolumeShape::SlopedTriSolid { vertices, indices }
                }
                other => {
                    return Err(L2g2Error::format(format!(
                        "WATER_VOLUMES[{i}] unknown shape_kind {other}"
                    )));
                }
            };

            let rec = WaterVolumeRecord {
                min,
                max,
                kind,
                shape,
            };
            rec.validate(i)?;
            volumes.push(rec);
        }

        if off != bytes.len() {
            return Err(L2g2Error::format(format!(
                "WATER_VOLUMES trailing bytes: parsed {off}, total {}",
                bytes.len()
            )));
        }

        Ok(Self {
            rx,
            ry,
            flags,
            volumes,
        })
    }
}

/// Returns `true` if `(px, py)` lies inside or on the boundary of convex polygon `verts`
/// (supports both CW and CCW winding). Uses `f64` cross products with a scale-relative
/// epsilon corresponding to `QUERY_EPS` perpendicular UE2 units so large world coordinates
/// (e.g. `~262,144u`, where `f32` cross-product ULPs reach `64–128 u²`) never misclassify
/// edge or interior points.
fn point_in_convex_poly_xy(verts: &[[f32; 2]], px: f32, py: f32) -> bool {
    let n = verts.len();
    if n < 3 {
        return false;
    }
    let px = f64::from(px);
    let py = f64::from(py);
    let qeps = f64::from(QUERY_EPS);
    let mut pos = false;
    let mut neg = false;
    for i in 0..n {
        let a = verts[i];
        let b = verts[(i + 1) % n];
        let ax = f64::from(a[0]);
        let ay = f64::from(a[1]);
        let dx = f64::from(b[0]) - ax;
        let dy = f64::from(b[1]) - ay;
        let edge_len = dx.hypot(dy);
        if edge_len <= 1e-12 {
            continue;
        }
        let cr = dx * (py - ay) - dy * (px - ax);
        let eps = (edge_len * qeps).max(1e-9);
        if cr > eps {
            pos = true;
        } else if cr < -eps {
            neg = true;
        }
        if pos && neg {
            return false;
        }
    }
    true
}

#[inline]
fn sanitize_surface_band(surface_band: f32) -> f32 {
    if surface_band.is_finite() && surface_band > 0.0 {
        surface_band
    } else {
        0.0
    }
}

/// Vertical column containment query against a triangulated 3D solid, optionally
/// matching up to `surface_band` units above each interval's top surface.
/// Strict interior matches take precedence over surface-band matches.
fn sample_sloped_tri_solid_with_band(
    vertices: &[[f32; 3]],
    indices: &[[u32; 3]],
    x: f32,
    y: f32,
    z_raw: f32,
    surface_band: f32,
) -> Option<(f32, f32)> {
    let qeps = f64::from(QUERY_EPS);
    let xf = f64::from(x);
    let yf = f64::from(y);
    let mut hits: Vec<f32> = Vec::with_capacity(4);
    for tri in indices {
        let a = vertices[tri[0] as usize];
        let b = vertices[tri[1] as usize];
        let c = vertices[tri[2] as usize];
        let ax = f64::from(a[0]);
        let ay = f64::from(a[1]);
        let bx = f64::from(b[0]);
        let by = f64::from(b[1]);
        let cx = f64::from(c[0]);
        let cy = f64::from(c[1]);
        let area2 = (bx - ax) * (cy - ay) - (cx - ax) * (by - ay);
        if area2.abs() < 1e-6 {
            continue;
        }
        let inv = area2.recip();
        let w0 = ((bx - xf) * (cy - yf) - (cx - xf) * (by - yf)) * inv;
        let w1 = ((cx - xf) * (ay - yf) - (ax - xf) * (cy - yf)) * inv;
        let w2 = 1.0 - w0 - w1;
        if w0 >= -qeps && w1 >= -qeps && w2 >= -qeps {
            let z_hit = (w0 * f64::from(a[2]) + w1 * f64::from(b[2]) + w2 * f64::from(c[2])) as f32;
            if z_hit.is_finite() {
                hits.push(z_hit);
            }
        }
    }
    if hits.len() < 2 {
        return None;
    }
    hits.sort_by(f32::total_cmp);
    // Deduplicate shared-edge/vertex crossings that land at the same Z.
    let mut dedup: Vec<f32> = Vec::with_capacity(hits.len());
    for z in hits {
        if dedup
            .last()
            .is_none_or(|&prev| (z - prev).abs() > Z_HIT_DEDUP_EPS)
        {
            dedup.push(z);
        }
    }
    if dedup.len() < 2 {
        return None;
    }
    if dedup.len().is_multiple_of(2) {
        for pair in dedup.as_chunks::<2>().0 {
            let lo = pair[0];
            let hi = pair[1];
            if z_raw >= lo - QUERY_EPS && z_raw <= hi + QUERY_EPS {
                return Some((lo, hi));
            }
        }
        if surface_band > 0.0 {
            for pair in dedup.as_chunks::<2>().0.iter().rev() {
                let lo = pair[0];
                let hi = pair[1];
                if z_raw > hi + QUERY_EPS && z_raw <= hi + surface_band + QUERY_EPS {
                    return Some((lo, hi));
                }
            }
        }
        return None;
    }
    // Odd count (rare grazing edge): match against outer envelope only when strictly bounded.
    let lo = dedup[0];
    let hi = dedup[dedup.len() - 1];
    if z_raw >= lo - QUERY_EPS && z_raw <= hi + surface_band + QUERY_EPS {
        Some((lo, hi))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rwv1_convex_prism_sloped_and_tiebreak_roundtrip() {
        let mut data = WaterVolumesData {
            rx: 23,
            ry: 18,
            flags: 0,
            volumes: vec![
                // Lower volume encoded first, should lose to higher max_z volume on overlap.
                WaterVolumeRecord {
                    min: [0.0, 0.0, -500.0],
                    max: [100.0, 100.0, -100.0],
                    kind: WaterKind::Unknown,
                    shape: WaterVolumeShape::ConvexPrism {
                        z_ref: -100.0,
                        slope_x: 0.0,
                        slope_y: 0.0,
                        verts_xy: vec![[0.0, 0.0], [100.0, 0.0], [100.0, 100.0], [0.0, 100.0]],
                    },
                },
                // Higher max_z sloped-top volume.
                WaterVolumeRecord {
                    min: [0.0, 0.0, -200.0],
                    max: [100.0, 100.0, 100.0],
                    kind: WaterKind::Unknown,
                    shape: WaterVolumeShape::ConvexPrism {
                        z_ref: 0.0,
                        slope_x: 1.0,
                        slope_y: 0.0,
                        verts_xy: vec![[0.0, 0.0], [100.0, 0.0], [100.0, 100.0], [0.0, 100.0]],
                    },
                },
            ],
        };
        data.sort_canonical();
        let mut buf = Vec::new();
        data.try_encode_payload(&mut buf).expect("encode rwv1");
        assert_eq!(buf.len(), data.serialized_bytes());
        let dec = WaterVolumesData::decode_payload(&buf).expect("decode rwv1");
        assert_eq!(dec, data);

        // At x=50, upper sloped surface is z = 0 + 1*50 = 50.
        assert_eq!(dec.water_volume_at(50.0, 50.0, 10.0), Some((-200.0, 50.0)));
        // Above sloped surface at x=50 (z=60), neither volume contains it.
        assert_eq!(dec.water_volume_at(50.0, 50.0, 60.0), None);
        // Below upper volume (-300), lower volume wins.
        assert_eq!(dec.water_volume_at(50.0, 50.0, -300.0), Some((-500.0, -100.0)));

        // Reject trailing byte and bad magic.
        let mut trailing = buf.clone();
        trailing.push(0);
        assert!(WaterVolumesData::decode_payload(&trailing).is_err());
        let mut bad_magic = buf;
        bad_magic[0] = b'X';
        assert!(WaterVolumesData::decode_payload(&bad_magic).is_err());
    }

    #[test]
    fn rwv1_sloped_tri_solid_roundtrip_and_query() {
        // Closed wedge prism: x in [0, 100], y in [0, 100], bottom z = 0, top z = 10 + x.
        let vertices = vec![
            [0.0, 0.0, 0.0],
            [100.0, 0.0, 0.0],
            [100.0, 100.0, 0.0],
            [0.0, 100.0, 0.0],
            [0.0, 0.0, 10.0],
            [100.0, 0.0, 110.0],
            [100.0, 100.0, 110.0],
            [0.0, 100.0, 10.0],
        ];
        let indices = vec![
            [0, 2, 1],
            [0, 3, 2],
            [4, 5, 6],
            [4, 6, 7],
            [0, 1, 5],
            [0, 5, 4],
            [2, 3, 7],
            [2, 7, 6],
            [0, 4, 7],
            [0, 7, 3],
            [1, 2, 6],
            [1, 6, 5],
        ];
        let data = WaterVolumesData {
            rx: 20,
            ry: 20,
            flags: 0,
            volumes: vec![WaterVolumeRecord {
                min: [0.0, 0.0, 0.0],
                max: [100.0, 100.0, 110.0],
                kind: WaterKind::Unknown,
                shape: WaterVolumeShape::SlopedTriSolid { vertices, indices },
            }],
        };
        let mut buf = Vec::new();
        data.try_encode_payload(&mut buf).expect("encode solid");
        let dec = WaterVolumesData::decode_payload(&buf).expect("decode solid");
        let (bot, top) = dec.water_volume_at(30.0, 50.0, 20.0).expect("inside wedge");
        assert!((bot - 0.0).abs() < 1e-3);
        assert!((top - 40.0).abs() < 1e-3);
        assert_eq!(dec.water_volume_at(30.0, 50.0, 50.0), None);
    }

    #[test]
    fn rwv1_surface_band_keeps_swim_band_and_strict_queries_dry() {
        let prism = WaterVolumesData {
            rx: 17,
            ry: 25,
            flags: 0,
            volumes: vec![WaterVolumeRecord {
                min: [0.0, 0.0, -4780.0],
                max: [100.0, 100.0, -3780.0],
                kind: WaterKind::Unknown,
                shape: WaterVolumeShape::ConvexPrism {
                    z_ref: -3780.0,
                    slope_x: 0.0,
                    slope_y: 0.0,
                    verts_xy: vec![[0.0, 0.0], [100.0, 0.0], [100.0, 100.0], [0.0, 100.0]],
                },
            }],
        };

        // Strict query stays dry even +1u above surface (drowning, wyverns, elevated docks).
        assert_eq!(prism.water_volume_at(50.0, 50.0, -3780.0), Some((-4780.0, -3780.0)));
        assert_eq!(prism.water_volume_at(50.0, 50.0, -3779.0), None);

        // Surface band (+1u..=+16u) returns the actual water surface (-3780.0), not expanded Z.
        for delta in [1.0f32, 8.0, WATER_SURFACE_BAND_Z] {
            assert_eq!(
                prism.water_volume_at_with_band(50.0, 50.0, -3780.0 + delta, WATER_SURFACE_BAND_Z),
                Some((-4780.0, -3780.0)),
                "delta=+{delta} must stay in surface swim band"
            );
        }
        // Beyond band (+17u, pier +130u, high flying +500u) stays dry.
        for z in [-3780.0 + WATER_SURFACE_BAND_Z + 1.0, -3650.0, -3280.0] {
            assert_eq!(
                prism.water_volume_at_with_band(50.0, 50.0, z, WATER_SURFACE_BAND_Z),
                None,
                "z={z} above surface band must stay dry"
            );
        }
        // Below bottom stays dry; negative/non-finite bands sanitize to 0.0.
        assert_eq!(
            prism.water_volume_at_with_band(50.0, 50.0, -4781.0, WATER_SURFACE_BAND_Z),
            None
        );
        assert_eq!(prism.water_volume_at_with_band(50.0, 50.0, -3779.0, -10.0), None);
        assert_eq!(prism.water_volume_at_with_band(50.0, 50.0, -3779.0, f32::NAN), None);
        assert_eq!(prism.water_volume_at_with_band(50.0, 50.0, -3779.0, f32::INFINITY), None);

        // Sloped-top ConvexPrism measures the band against the local sloped surface (50.0 at x=50).
        let sloped = WaterVolumesData {
            rx: 20,
            ry: 20,
            flags: 0,
            volumes: vec![WaterVolumeRecord {
                min: [0.0, 0.0, -200.0],
                max: [100.0, 100.0, 100.0],
                kind: WaterKind::Unknown,
                shape: WaterVolumeShape::ConvexPrism {
                    z_ref: 0.0,
                    slope_x: 1.0,
                    slope_y: 0.0,
                    verts_xy: vec![[0.0, 0.0], [100.0, 0.0], [100.0, 100.0], [0.0, 100.0]],
                },
            }],
        };
        assert_eq!(sloped.water_volume_at(50.0, 50.0, 51.0), None);
        assert_eq!(
            sloped.water_volume_at_with_band(50.0, 50.0, 66.0, WATER_SURFACE_BAND_Z),
            Some((-200.0, 50.0))
        );
        assert_eq!(
            sloped.water_volume_at_with_band(50.0, 50.0, 67.0, WATER_SURFACE_BAND_Z),
            None
        );

        // SlopedTriSolid wedge (top z=40.0 at x=30): +16u inside band, +17u dry, strict stays dry.
        let vertices = vec![
            [0.0, 0.0, 0.0],
            [100.0, 0.0, 0.0],
            [100.0, 100.0, 0.0],
            [0.0, 100.0, 0.0],
            [0.0, 0.0, 10.0],
            [100.0, 0.0, 110.0],
            [100.0, 100.0, 110.0],
            [0.0, 100.0, 10.0],
        ];
        let indices = vec![
            [0, 2, 1],
            [0, 3, 2],
            [4, 5, 6],
            [4, 6, 7],
            [0, 1, 5],
            [0, 5, 4],
            [2, 3, 7],
            [2, 7, 6],
            [0, 4, 7],
            [0, 7, 3],
            [1, 2, 6],
            [1, 6, 5],
        ];
        let solid = WaterVolumesData {
            rx: 20,
            ry: 20,
            flags: 0,
            volumes: vec![WaterVolumeRecord {
                min: [0.0, 0.0, 0.0],
                max: [100.0, 100.0, 110.0],
                kind: WaterKind::Unknown,
                shape: WaterVolumeShape::SlopedTriSolid { vertices, indices },
            }],
        };
        assert_eq!(solid.water_volume_at(30.0, 50.0, 41.0), None);
        let (bot, top) = solid
            .water_volume_at_with_band(30.0, 50.0, 56.0, WATER_SURFACE_BAND_Z)
            .expect("wedge +16u in band");
        assert!((bot - 0.0).abs() < 1e-3);
        assert!((top - 40.0).abs() < 1e-3);
        assert_eq!(
            solid.water_volume_at_with_band(30.0, 50.0, 57.0, WATER_SURFACE_BAND_Z),
            None
        );
    }
}
