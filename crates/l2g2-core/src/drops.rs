//! Zero-dependency pure-safe-Rust runtime representation, `RDO1` codec, and
//! validation engine for `L2G2` Section `0x0007` (`DROP_LINKS`, optional, `RawUe2`).

use crate::detail::NavMeshDetail;
use crate::error::{L2g2Error, Result};
use crate::navmesh::{NO_POLY_NEIGHBOR, NavMeshData, NavVertex};
use crate::types::{REGION_WORLD_SIZE, SurfaceTag, read_i16, read_u16, read_u32};
use crate::water::SWIM_DEPTH_THRESHOLD;

/// Payload magic for `L2G2` Section `0x0007` (`DROP_LINKS`).
pub const DROP_LINKS_MAGIC: [u8; 4] = *b"RDO1";
/// `RDO1` format version byte.
pub const DROP_LINKS_FORMAT_VERSION: u8 = 1;
/// Exact `RDO1` header length in bytes (little-endian, zero implicit padding).
pub const DROP_LINKS_HEADER_LEN: usize = 24;
/// Exact `RDO1` record length in bytes (little-endian, zero implicit padding).
pub const DROP_RECORD_LEN: usize = 24;
/// Known `RDO1` header `flags` bits (`0` in format version `1`).
pub const RDO1_KNOWN_FLAGS: u8 = 0;

/// Per-record flag: drop link may be traversed by non-player actors (bots/NPCs).
/// Default `0` on all baked records so bots never step off cliffs unless explicitly opted in.
pub const DROP_FLAG_BOT_ALLOWED: u8 = 1 << 0;
/// Per-record flag: `WaterJump` landing water depth exceeds [`SWIM_DEPTH_THRESHOLD`] (`> 48u`).
pub const DROP_FLAG_WATER_DEEP: u8 = 1 << 1;
/// Per-record flag: `WaterJump` landing water depth is shallow (`0 < depth <= 48u`).
pub const DROP_FLAG_WATER_SHALLOW: u8 = 1 << 2;
/// Known per-record `flags` bits.
pub const DROP_KNOWN_FLAGS: u8 =
    DROP_FLAG_BOT_ALLOWED | DROP_FLAG_WATER_DEEP | DROP_FLAG_WATER_SHALLOW;

/// Maximum `RDO1` records allowed in a single region section.
pub const MAX_DROP_RECORDS: usize = 1_048_576;
/// Minimum drop height threshold (UE2 units): records require `drop_height_u > 20`.
pub const MIN_DROP_HEIGHT_U: u16 = 20;
/// Damaging dry drop height threshold (UE2 units): `DamagingDrop` requires `drop_height_u > 333`.
pub const FALL_HEIGHT_U: u16 = 333;
/// Maximum vertical tolerance (UE2 units) between `land_z_raw` and `to_poly` surface Z.
pub const LAND_Z_MATCH_TOL_U: f32 = 20.0;

/// Directed one-way drop-link classification (`0..=3`).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DropKind {
    SlopeSlide = 0,
    SafeDrop = 1,
    DamagingDrop = 2,
    WaterJump = 3,
}

impl DropKind {
    /// Decodes a [`DropKind`] discriminant (`0..=3`), failing closed on values `> 3`.
    #[inline]
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Self::SlopeSlide),
            1 => Ok(Self::SafeDrop),
            2 => Ok(Self::DamagingDrop),
            3 => Ok(Self::WaterJump),
            other => Err(L2g2Error::format(format!(
                "DROP_LINKS invalid DropKind {other} (expected 0..=3)"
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
            Self::SlopeSlide => "slope_slide",
            Self::SafeDrop => "safe_drop",
            Self::DamagingDrop => "damaging_drop",
            Self::WaterJump => "water_jump",
        }
    }

    #[inline]
    pub const fn is_water(self) -> bool {
        matches!(self, Self::WaterJump)
    }

    #[inline]
    pub const fn is_damaging(self) -> bool {
        matches!(self, Self::DamagingDrop)
    }
}

/// Single `24`-byte directed one-way drop-link record in `RDO1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DropRecord {
    pub from_poly: u32,
    pub to_poly: u32,
    pub from_edge_idx: u8,
    pub kind: DropKind,
    pub flags: u8,
    pub entry_t_q16: u16,
    pub drop_height_u: u16,
    pub land_x_cell: u16,
    pub land_y_cell: u16,
    pub land_z_raw: i16,
    pub water_depth_u: u16,
}

impl DropRecord {
    /// Canonical strictly-ascending sort key: `(from_poly, from_edge_idx, entry_t_q16, to_poly)`.
    #[inline]
    pub const fn sort_key(&self) -> (u32, u8, u16, u32) {
        (
            self.from_poly,
            self.from_edge_idx,
            self.entry_t_q16,
            self.to_poly,
        )
    }

    #[inline]
    pub const fn bot_allowed(&self) -> bool {
        (self.flags & DROP_FLAG_BOT_ALLOWED) != 0
    }

    #[inline]
    pub const fn is_water_deep(&self) -> bool {
        (self.flags & DROP_FLAG_WATER_DEEP) != 0
    }

    #[inline]
    pub const fn is_water_shallow(&self) -> bool {
        (self.flags & DROP_FLAG_WATER_SHALLOW) != 0
    }

    /// Normalized position along source edge `(v0 -> v1)` in `[0.0, 1.0]`.
    #[inline]
    pub fn entry_t(&self) -> f32 {
        f32::from(self.entry_t_q16) / 65535.0
    }

    /// Converts quantized region-local landing cell coordinates to raw UE2 world XY.
    #[inline]
    pub fn land_world_xy(&self, nm: &NavMeshData) -> [f32; 2] {
        let (ox, oy) = nm.region_origin();
        let cs = f32::from(nm.cs);
        [
            ox + f32::from(self.land_x_cell) * cs,
            oy + f32::from(self.land_y_cell) * cs,
        ]
    }

    /// Returns the raw UE2 landing position `[x, y, land_z_raw]`.
    #[inline]
    pub fn land_pos_raw(&self, nm: &NavMeshData) -> [f32; 3] {
        let [lx, ly] = self.land_world_xy(nm);
        [lx, ly, f32::from(self.land_z_raw)]
    }

    /// Computes this record's source-edge entry point (using `detail` Z when loaded)
    /// and outward unit XY edge normal.
    pub fn entry_point_and_outward_normal(
        &self,
        nm: &NavMeshData,
        detail: Option<&NavMeshDetail>,
    ) -> Option<([f32; 3], [f32; 2])> {
        let (p0, p1, out_n) =
            edge_endpoints_and_outward_normal_xy(nm, self.from_poly, usize::from(self.from_edge_idx))?;
        let t = self.entry_t();
        let ex = p0[0] + (p1[0] - p0[0]) * t;
        let ey = p0[1] + (p1[1] - p0[1]) * t;
        let ez = nm.poly_surface_z_at_xy(self.from_poly, ex, ey, detail);
        Some(([ex, ey, ez], out_n))
    }

    fn validate_intrinsic(&self, idx: usize, poly_count: u32) -> Result<()> {
        if (self.flags & !DROP_KNOWN_FLAGS) != 0 {
            return Err(L2g2Error::format(format!(
                "DROP_LINKS[{idx}] unknown flags {:#04x}",
                self.flags
            )));
        }
        if self.from_poly >= poly_count || self.to_poly >= poly_count {
            return Err(L2g2Error::format(format!(
                "DROP_LINKS[{idx}] poly index out of range: from={} to={} count={poly_count}",
                self.from_poly, self.to_poly
            )));
        }
        if self.from_poly == self.to_poly {
            return Err(L2g2Error::format(format!(
                "DROP_LINKS[{idx}] self-loop from_poly == to_poly == {}",
                self.from_poly
            )));
        }
        if self.drop_height_u <= MIN_DROP_HEIGHT_U {
            return Err(L2g2Error::format(format!(
                "DROP_LINKS[{idx}] drop_height_u {} must be > {MIN_DROP_HEIGHT_U}",
                self.drop_height_u
            )));
        }
        match self.kind {
            DropKind::DamagingDrop => {
                if self.drop_height_u <= FALL_HEIGHT_U {
                    return Err(L2g2Error::format(format!(
                        "DROP_LINKS[{idx}] DamagingDrop drop_height_u {} must be > {FALL_HEIGHT_U}",
                        self.drop_height_u
                    )));
                }
                if self.water_depth_u != 0
                    || (self.flags & (DROP_FLAG_WATER_DEEP | DROP_FLAG_WATER_SHALLOW)) != 0
                {
                    return Err(L2g2Error::format(format!(
                        "DROP_LINKS[{idx}] dry kind {:?} must have zero water_depth_u and no water flags",
                        self.kind
                    )));
                }
            }
            DropKind::SlopeSlide | DropKind::SafeDrop => {
                if self.water_depth_u != 0
                    || (self.flags & (DROP_FLAG_WATER_DEEP | DROP_FLAG_WATER_SHALLOW)) != 0
                {
                    return Err(L2g2Error::format(format!(
                        "DROP_LINKS[{idx}] dry kind {:?} must have zero water_depth_u and no water flags",
                        self.kind
                    )));
                }
            }
            DropKind::WaterJump => {
                if self.water_depth_u == 0 {
                    return Err(L2g2Error::format(format!(
                        "DROP_LINKS[{idx}] WaterJump must have water_depth_u > 0"
                    )));
                }
                let water_bits = self.flags & (DROP_FLAG_WATER_DEEP | DROP_FLAG_WATER_SHALLOW);
                if water_bits.count_ones() != 1 {
                    return Err(L2g2Error::format(format!(
                        "DROP_LINKS[{idx}] WaterJump must set exactly one of WATER_DEEP/WATER_SHALLOW (flags={:#04x})",
                        self.flags
                    )));
                }
                let expect_deep = f32::from(self.water_depth_u) > SWIM_DEPTH_THRESHOLD;
                let has_deep = (self.flags & DROP_FLAG_WATER_DEEP) != 0;
                if has_deep != expect_deep {
                    return Err(L2g2Error::format(format!(
                        "DROP_LINKS[{idx}] WaterJump depth {}u disagrees with deep flag ({has_deep})",
                        self.water_depth_u
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Returns `true` when both endpoints of an edge lie on the same region border
/// (`x_cell == 0`, `x_cell == max_cell`, `y_cell == 0`, or `y_cell == max_cell`).
#[inline]
pub const fn is_border_edge(v0: NavVertex, v1: NavVertex, max_cell: u16) -> bool {
    (v0.x_cell == 0 && v1.x_cell == 0)
        || (v0.x_cell == max_cell && v1.x_cell == max_cell)
        || (v0.y_cell == 0 && v1.y_cell == 0)
        || (v0.y_cell == max_cell && v1.y_cell == max_cell)
}

/// Returns `(p0_raw, p1_raw, outward_unit_xy)` for edge `edge_idx` of polygon `pid`,
/// oriented outward relative to the convex polygon's centroid (independent of CW/CCW winding).
pub fn edge_endpoints_and_outward_normal_xy(
    nm: &NavMeshData,
    pid: u32,
    edge_idx: usize,
) -> Option<([f32; 3], [f32; 3], [f32; 2])> {
    if pid as usize >= nm.poly_count() {
        return None;
    }
    let verts = nm.poly_vert_indices(pid);
    let n = verts.len();
    if edge_idx >= n || n < 3 {
        return None;
    }
    let p0 = nm.vertex_world(verts[edge_idx]);
    let p1 = nm.vertex_world(verts[(edge_idx + 1) % n]);
    let ex = p1[0] - p0[0];
    let ey = p1[1] - p0[1];
    let len = ex.hypot(ey);
    if !len.is_finite() || len < 1e-4 {
        return None;
    }
    let inv = len.recip();
    let cand_a = [ey * inv, -ex * inv];
    let cand_b = [-ey * inv, ex * inv];
    let c = nm.poly_centroid(pid);
    let mx = (p0[0] + p1[0]) * 0.5;
    let my = (p0[1] + p1[1]) * 0.5;
    let dx = mx - c[0];
    let dy = my - c[1];
    let dot_a = dx * cand_a[0] + dy * cand_a[1];
    let dot_b = dx * cand_b[0] + dy * cand_b[1];
    let out_n = if dot_a >= dot_b { cand_a } else { cand_b };
    Some((p0, p1, out_n))
}

/// Runtime decoded representation of optional `L2G2` Section `0x0007` (`RDO1`).
///
/// Disk stores only the flat header and strictly sorted record array (`24 + 24 * N` bytes).
/// Runtime builds a CSR `poly_offsets` index (`len = rnm1_poly_count + 1`) for `O(1)`
/// per-polygon lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DropLinksData {
    pub flags: u8,
    pub rnm1_poly_count: u32,
    pub rnm1_crc32: u32,
    pub records: Vec<DropRecord>,
    pub poly_offsets: Vec<u32>,
}

impl DropLinksData {
    /// Constructs a validated [`DropLinksData`] from strictly sorted `records` and builds
    /// the `O(1)` CSR `poly_offsets` index.
    pub fn new(
        rnm1_poly_count: u32,
        rnm1_crc32: u32,
        records: Vec<DropRecord>,
    ) -> Result<Self> {
        let data = Self {
            flags: 0,
            rnm1_poly_count,
            rnm1_crc32,
            poly_offsets: Self::build_poly_offsets(rnm1_poly_count, &records)?,
            records,
        };
        data.validate_header_and_records()?;
        Ok(data)
    }

    /// Creates an empty `RDO1` section bound to `(rnm1_poly_count, rnm1_crc32)`.
    pub fn empty(rnm1_poly_count: u32, rnm1_crc32: u32) -> Self {
        Self {
            flags: 0,
            rnm1_poly_count,
            rnm1_crc32,
            records: Vec::new(),
            poly_offsets: vec![0; rnm1_poly_count as usize + 1],
        }
    }

    /// Builds CSR `poly_offsets` (`len = poly_count + 1`) in one `O(poly_count + records.len())`
    /// pass, verifying strictly ascending `(from_poly, from_edge_idx, entry_t_q16, to_poly)`.
    pub fn build_poly_offsets(poly_count: u32, records: &[DropRecord]) -> Result<Vec<u32>> {
        if records.len() > MAX_DROP_RECORDS {
            return Err(L2g2Error::format(format!(
                "DROP_LINKS record_count {} exceeds limit {MAX_DROP_RECORDS}",
                records.len()
            )));
        }
        let mut offsets = vec![0u32; poly_count as usize + 1];
        let mut prev_key: Option<(u32, u8, u16, u32)> = None;
        for (i, rec) in records.iter().enumerate() {
            if rec.from_poly >= poly_count {
                return Err(L2g2Error::format(format!(
                    "DROP_LINKS[{i}] from_poly {} >= rnm1_poly_count {poly_count}",
                    rec.from_poly
                )));
            }
            let key = rec.sort_key();
            if let Some(prev) = prev_key
                && key <= prev
            {
                return Err(L2g2Error::format(format!(
                    "DROP_LINKS[{i}] records must be strictly ascending without duplicates: prev={prev:?} cur={key:?}"
                )));
            }
            prev_key = Some(key);
            offsets[rec.from_poly as usize + 1] += 1;
        }
        for i in 1..offsets.len() {
            offsets[i] += offsets[i - 1];
        }
        Ok(offsets)
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// `O(1)` slice of outgoing drop-link records originating from `pid`.
    #[inline]
    pub fn drops_from_poly(&self, pid: u32) -> &[DropRecord] {
        let idx = pid as usize;
        let Some(&start) = self.poly_offsets.get(idx) else {
            return &[];
        };
        let Some(&end) = self.poly_offsets.get(idx + 1) else {
            return &[];
        };
        let (s, e) = (start as usize, end as usize);
        if s > e || e > self.records.len() {
            return &[];
        }
        &self.records[s..e]
    }

    /// Returns record counts indexed by `DropKind as usize` (`0..=3`).
    pub fn drop_count_by_kind(&self) -> [u64; 4] {
        let mut counts = [0u64; 4];
        for r in &self.records {
            counts[r.kind.as_u8() as usize] += 1;
        }
        counts
    }

    /// Exact serialized payload length (`24 + 24 * records.len()`).
    #[inline]
    pub fn serialized_bytes(&self) -> usize {
        DROP_LINKS_HEADER_LEN + self.records.len() * DROP_RECORD_LEN
    }

    /// Runtime heap + struct footprint in bytes (includes CSR `poly_offsets`).
    #[inline]
    pub fn ram_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.records.capacity() * std::mem::size_of::<DropRecord>()
            + self.poly_offsets.capacity() * std::mem::size_of::<u32>()
    }

    fn validate_header_and_records(&self) -> Result<()> {
        if (self.flags & !RDO1_KNOWN_FLAGS) != 0 {
            return Err(L2g2Error::format(format!(
                "DROP_LINKS unsupported flags {:#04x}",
                self.flags
            )));
        }
        if self.records.len() > MAX_DROP_RECORDS {
            return Err(L2g2Error::format(format!(
                "DROP_LINKS record_count {} exceeds limit {MAX_DROP_RECORDS}",
                self.records.len()
            )));
        }
        let mut prev_key: Option<(u32, u8, u16, u32)> = None;
        for (i, rec) in self.records.iter().enumerate() {
            let key = rec.sort_key();
            if let Some(prev) = prev_key
                && key <= prev
            {
                return Err(L2g2Error::format(format!(
                    "DROP_LINKS[{i}] records must be strictly ascending without duplicates: prev={prev:?} cur={key:?}"
                )));
            }
            prev_key = Some(key);
            rec.validate_intrinsic(i, self.rnm1_poly_count)?;
        }
        Ok(())
    }

    /// Encodes this `RDO1` payload (little-endian `24 B` header + `24 B` × `N` records).
    pub fn encode_payload(&self, out: &mut Vec<u8>) {
        out.reserve(self.serialized_bytes());
        out.extend_from_slice(&DROP_LINKS_MAGIC);
        out.push(DROP_LINKS_FORMAT_VERSION);
        out.push(self.flags);
        out.extend_from_slice(&0u16.to_le_bytes()); // reserved0
        out.extend_from_slice(&self.rnm1_poly_count.to_le_bytes());
        out.extend_from_slice(&self.rnm1_crc32.to_le_bytes());
        out.extend_from_slice(&(self.records.len() as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // reserved1

        for r in &self.records {
            out.extend_from_slice(&r.from_poly.to_le_bytes());
            out.extend_from_slice(&r.to_poly.to_le_bytes());
            out.push(r.from_edge_idx);
            out.push(r.kind.as_u8());
            out.push(r.flags);
            out.push(0u8); // reserved
            out.extend_from_slice(&r.entry_t_q16.to_le_bytes());
            out.extend_from_slice(&r.drop_height_u.to_le_bytes());
            out.extend_from_slice(&r.land_x_cell.to_le_bytes());
            out.extend_from_slice(&r.land_y_cell.to_le_bytes());
            out.extend_from_slice(&r.land_z_raw.to_le_bytes());
            out.extend_from_slice(&r.water_depth_u.to_le_bytes());
        }
    }

    /// Validates all header, ordering, uniqueness, and per-record intrinsic invariants, then encodes.
    pub fn try_encode_payload(&self, out: &mut Vec<u8>) -> Result<()> {
        self.validate_header_and_records()?;
        self.encode_payload(out);
        Ok(())
    }

    /// Strictly decodes and validates an `RDO1` (`0x0007`) payload and builds CSR `poly_offsets`.
    pub fn decode_payload(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < DROP_LINKS_HEADER_LEN {
            return Err(L2g2Error::format(format!(
                "DROP_LINKS payload too short: {} bytes",
                bytes.len()
            )));
        }
        if bytes[0..4] != DROP_LINKS_MAGIC {
            return Err(L2g2Error::format("DROP_LINKS invalid magic"));
        }
        if bytes[4] != DROP_LINKS_FORMAT_VERSION {
            return Err(L2g2Error::format(format!(
                "DROP_LINKS unsupported format_version {}",
                bytes[4]
            )));
        }
        let flags = bytes[5];
        if (flags & !RDO1_KNOWN_FLAGS) != 0 {
            return Err(L2g2Error::format(format!(
                "DROP_LINKS unknown header flags {flags:#04x}"
            )));
        }
        let reserved0 = read_u16(bytes, 6)?;
        if reserved0 != 0 {
            return Err(L2g2Error::format(format!(
                "DROP_LINKS non-zero reserved0: {reserved0}"
            )));
        }
        let rnm1_poly_count = read_u32(bytes, 8)?;
        let rnm1_crc32 = read_u32(bytes, 12)?;
        let record_count = read_u32(bytes, 16)? as usize;
        if record_count > MAX_DROP_RECORDS {
            return Err(L2g2Error::format(format!(
                "DROP_LINKS record_count {record_count} exceeds limit {MAX_DROP_RECORDS}"
            )));
        }
        let reserved1 = read_u32(bytes, 20)?;
        if reserved1 != 0 {
            return Err(L2g2Error::format(format!(
                "DROP_LINKS non-zero reserved1: {reserved1}"
            )));
        }
        let expected_len = DROP_LINKS_HEADER_LEN
            .checked_add(
                record_count
                    .checked_mul(DROP_RECORD_LEN)
                    .ok_or_else(|| L2g2Error::format("DROP_LINKS length overflow"))?,
            )
            .ok_or_else(|| L2g2Error::format("DROP_LINKS length overflow"))?;
        if bytes.len() != expected_len {
            return Err(L2g2Error::format(format!(
                "DROP_LINKS length mismatch: got {} bytes, expected {expected_len}",
                bytes.len()
            )));
        }

        let mut records = Vec::with_capacity(record_count);
        let mut prev_key: Option<(u32, u8, u16, u32)> = None;
        let mut off = DROP_LINKS_HEADER_LEN;
        for i in 0..record_count {
            let from_poly = read_u32(bytes, off)?;
            let to_poly = read_u32(bytes, off + 4)?;
            let from_edge_idx = bytes[off + 8];
            let kind = DropKind::from_u8(bytes[off + 9])?;
            let rflags = bytes[off + 10];
            let reserved = bytes[off + 11];
            if reserved != 0 {
                return Err(L2g2Error::format(format!(
                    "DROP_LINKS[{i}] non-zero reserved byte: {reserved}"
                )));
            }
            let entry_t_q16 = read_u16(bytes, off + 12)?;
            let drop_height_u = read_u16(bytes, off + 14)?;
            let land_x_cell = read_u16(bytes, off + 16)?;
            let land_y_cell = read_u16(bytes, off + 18)?;
            let land_z_raw = read_i16(bytes, off + 20)?;
            let water_depth_u = read_u16(bytes, off + 22)?;
            off += DROP_RECORD_LEN;

            let rec = DropRecord {
                from_poly,
                to_poly,
                from_edge_idx,
                kind,
                flags: rflags,
                entry_t_q16,
                drop_height_u,
                land_x_cell,
                land_y_cell,
                land_z_raw,
                water_depth_u,
            };
            let key = rec.sort_key();
            if let Some(prev) = prev_key
                && key <= prev
            {
                return Err(L2g2Error::format(format!(
                    "DROP_LINKS[{i}] records must be strictly ascending without duplicates: prev={prev:?} cur={key:?}"
                )));
            }
            prev_key = Some(key);
            rec.validate_intrinsic(i, rnm1_poly_count)?;
            records.push(rec);
        }

        let poly_offsets = Self::build_poly_offsets(rnm1_poly_count, &records)?;
        Ok(Self {
            flags,
            rnm1_poly_count,
            rnm1_crc32,
            records,
            poly_offsets,
        })
    }

    /// Validates all cross-section invariants against `RNM1` (and `RDM1` when present).
    /// Fails closed on any CRC mismatch, polygon/edge mismatch, border edge, cell overflow,
    /// non-walkable polygon, or `land_z_raw` deviation `> 20u`.
    pub fn validate_against_rnm1_crc(
        &self,
        nm: &NavMeshData,
        rnm1_crc32: u32,
        detail: Option<&NavMeshDetail>,
    ) -> Result<()> {
        if self.rnm1_poly_count as usize != nm.poly_count() {
            return Err(L2g2Error::format(format!(
                "DROP_LINKS rnm1_poly_count {} != RNM1 poly_count {}",
                self.rnm1_poly_count,
                nm.poly_count()
            )));
        }
        if self.rnm1_crc32 != rnm1_crc32 {
            return Err(L2g2Error::CrcMismatch {
                scope: "DROP_LINKS->RNM1",
                expected: rnm1_crc32,
                actual: self.rnm1_crc32,
            });
        }
        self.validate_header_and_records()?;

        let expected_offsets = Self::build_poly_offsets(self.rnm1_poly_count, &self.records)?;
        if self.poly_offsets != expected_offsets {
            return Err(L2g2Error::format(
                "DROP_LINKS CSR poly_offsets inconsistent with records",
            ));
        }

        let max_cell = (REGION_WORLD_SIZE / i32::from(nm.cs)) as u16;
        for (i, rec) in self.records.iter().enumerate() {
            let from_meta = &nm.poly_meta[rec.from_poly as usize];
            let to_meta = &nm.poly_meta[rec.to_poly as usize];
            let from_tag = SurfaceTag::from_u8(from_meta.surface_tag)?;
            let to_tag = SurfaceTag::from_u8(to_meta.surface_tag)?;
            if !from_tag.is_walkable() {
                return Err(L2g2Error::format(format!(
                    "DROP_LINKS[{i}] from_poly {} has non-walkable tag {:?}",
                    rec.from_poly, from_tag
                )));
            }
            if !to_tag.is_walkable() {
                return Err(L2g2Error::format(format!(
                    "DROP_LINKS[{i}] to_poly {} has non-walkable tag {:?}",
                    rec.to_poly, to_tag
                )));
            }

            let verts = nm.poly_vert_indices(rec.from_poly);
            let edge_idx = usize::from(rec.from_edge_idx);
            if edge_idx >= verts.len() {
                return Err(L2g2Error::format(format!(
                    "DROP_LINKS[{i}] from_edge_idx {edge_idx} >= poly {} vert_count {}",
                    rec.from_poly,
                    verts.len()
                )));
            }
            let nbr = nm.poly_neighbors(rec.from_poly)[edge_idx];
            if nbr != NO_POLY_NEIGHBOR {
                return Err(L2g2Error::format(format!(
                    "DROP_LINKS[{i}] from_poly {} edge {edge_idx} is linked to {nbr}, not WALL",
                    rec.from_poly
                )));
            }
            let v0 = nm.vertices[verts[edge_idx] as usize];
            let v1 = nm.vertices[verts[(edge_idx + 1) % verts.len()] as usize];
            if is_border_edge(v0, v1, max_cell) {
                return Err(L2g2Error::format(format!(
                    "DROP_LINKS[{i}] from_poly {} edge {edge_idx} lies on region border",
                    rec.from_poly
                )));
            }

            if rec.land_x_cell > max_cell || rec.land_y_cell > max_cell {
                return Err(L2g2Error::format(format!(
                    "DROP_LINKS[{i}] land cell ({}, {}) exceeds max_cell {max_cell}",
                    rec.land_x_cell, rec.land_y_cell
                )));
            }

            let [land_x, land_y] = rec.land_world_xy(nm);
            let to_surface_z = nm.poly_surface_z_at_xy(rec.to_poly, land_x, land_y, detail);
            let z_err = (f32::from(rec.land_z_raw) - to_surface_z).abs();
            if z_err > LAND_Z_MATCH_TOL_U {
                return Err(L2g2Error::format(format!(
                    "DROP_LINKS[{i}] land_z_raw {} differs from to_poly {} surface Z {to_surface_z:.2} by {z_err:.2}u (> {LAND_Z_MATCH_TOL_U}u)",
                    rec.land_z_raw, rec.to_poly
                )));
            }
        }
        Ok(())
    }
}
