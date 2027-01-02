//! `L2G2` v1.0 container codec (`64 B` header, `24 B` directory, `8 B` alignment, dual CRC32)
//! and runtime [`L2g2Region`] query engine.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use crate::bvh::{BvhData, BvhStats};
use crate::crc32::crc32;
use crate::error::{L2g2Error, Result};
use crate::navmesh::{MIN_RELOCATE_COMPONENT_POLYS, NavMeshData, NavPathResult, PolyInfo};
use crate::types::{
    DismountOutcome, L2G2_DIR_ENTRY_LEN, L2G2_HEADER_LEN, L2G2_MAGIC, L2G2_SCHEMA_MAJOR,
    L2G2_SECTION_ALIGN, MAX_REGION_BYTES, REGION_WORLD_SIZE, RayHit,
    SEC_FLAG_COMPRESSED, SEC_FLAG_REQUIRED, SEC_KNOWN_FLAGS, SECTION_KIND_METADATA_JSON,
    SECTION_KIND_NAVMESH, SECTION_KIND_SPAN_GRID, SECTION_KIND_STATIC_LOS_BVH,
    SECTION_KIND_WATER_VOLUMES, SectionDirEntry, SurfaceTag, ZFrame, align_up, raw_to_server_z,
    read_i32, read_u16, read_u32, read_u64, server_to_raw_z,
};

/// Maximum vertical gap (UE2 units) between a BVH surface hit and a `NavMesh` polygon
/// for matching the hit to a walkable/ramp/bridge polygon (`< min_clearance = 46u`).
const NAVMESH_SURFACE_Z_TOL_UE2: f32 = 20.0;
/// Normal Z threshold separating sloped roofs from flat detached slabs on non-NavMesh hits.
const STEEP_ROOF_NZ_LIMIT: f32 = 0.70;

/// Parsed `64`-byte `L2G2` v1.0 header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct L2g2Header {
    pub schema_major: u16,
    pub schema_minor: u16,
    pub header_flags: u16,
    pub rx: u8,
    pub ry: u8,
    pub z_frame: ZFrame,
    pub compression: u8,
    pub cs: u8,
    pub ch: u8,
    pub max_slope_deg_x100: u16,
    pub min_clearance_u: u16,
    pub section_count: u16,
    pub header_crc32: u32,
    pub payload_crc32: u32,
    pub total_file_len: u64,
    pub world_min_x: i32,
    pub world_min_y: i32,
    pub z_origin_raw: i32,
    pub z_span_raw: u32,
}

/// Parameters for encoding a `64`-byte `L2G2` v1.0 container header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodeHeaderParams {
    pub schema_major: u16,
    pub schema_minor: u16,
    pub rx: u8,
    pub ry: u8,
    pub z_frame: ZFrame,
    pub cs: u8,
    pub ch: u8,
    pub max_slope_deg_x100: u16,
    pub min_clearance_u: u16,
    pub z_origin_raw: i32,
    pub z_span_raw: u32,
}

/// Verified container header plus validated directory entries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedContainer {
    pub header: L2g2Header,
    pub sections: Vec<SectionDirEntry>,
    pub dir_end: usize,
}

/// Encodes an `L2G2` v1.0 container from `(kind, flags, payload)` tuples with 8 B alignment
/// and dual header/payload IEEE CRC-32 checksums.
pub fn encode_container(params: EncodeHeaderParams, sections: &[(u16, u16, Vec<u8>)]) -> Vec<u8> {
    let dir_start = L2G2_HEADER_LEN;
    let dir_end = dir_start + sections.len() * L2G2_DIR_ENTRY_LEN;
    let mut cursor = dir_end;
    let mut entries = Vec::with_capacity(sections.len());
    for (kind, flags, payload) in sections {
        let off = align_up(cursor, L2G2_SECTION_ALIGN);
        entries.push(SectionDirEntry {
            kind: *kind,
            flags: *flags,
            crc32: crc32(payload),
            offset: off as u64,
            stored_len: payload.len() as u32,
            decoded_len: payload.len() as u32,
        });
        cursor = off + payload.len();
    }
    let total_len = cursor;
    let mut out = vec![0u8; total_len];

    for (entry, (_, _, payload)) in entries.iter().zip(sections.iter()) {
        let s = entry.offset as usize;
        out[s..s + payload.len()].copy_from_slice(payload);
    }

    let payload_crc = crc32(&out[dir_end..total_len]);

    for (i, e) in entries.iter().enumerate() {
        let p = dir_start + i * L2G2_DIR_ENTRY_LEN;
        out[p..p + 2].copy_from_slice(&e.kind.to_le_bytes());
        out[p + 2..p + 4].copy_from_slice(&e.flags.to_le_bytes());
        out[p + 4..p + 8].copy_from_slice(&e.crc32.to_le_bytes());
        out[p + 8..p + 16].copy_from_slice(&e.offset.to_le_bytes());
        out[p + 16..p + 20].copy_from_slice(&e.stored_len.to_le_bytes());
        out[p + 20..p + 24].copy_from_slice(&e.decoded_len.to_le_bytes());
    }

    let world_min_x = (i32::from(params.rx) - 20) * REGION_WORLD_SIZE;
    let world_min_y = (i32::from(params.ry) - 18) * REGION_WORLD_SIZE;
    out[0..4].copy_from_slice(&L2G2_MAGIC);
    out[4..6].copy_from_slice(&params.schema_major.to_le_bytes());
    out[6..8].copy_from_slice(&params.schema_minor.to_le_bytes());
    out[8..10].copy_from_slice(&0u16.to_le_bytes());
    out[10] = params.rx;
    out[11] = params.ry;
    out[12] = params.z_frame as u8;
    out[13] = 0; // compression = None
    out[14] = params.cs;
    out[15] = params.ch;
    out[16..18].copy_from_slice(&params.max_slope_deg_x100.to_le_bytes());
    out[18..20].copy_from_slice(&params.min_clearance_u.to_le_bytes());
    out[20..22].copy_from_slice(&(entries.len() as u16).to_le_bytes());
    out[22..24].copy_from_slice(&0u16.to_le_bytes());
    out[24..28].copy_from_slice(&0u32.to_le_bytes());
    out[28..32].copy_from_slice(&payload_crc.to_le_bytes());
    out[32..40].copy_from_slice(&(total_len as u64).to_le_bytes());
    out[40..44].copy_from_slice(&world_min_x.to_le_bytes());
    out[44..48].copy_from_slice(&world_min_y.to_le_bytes());
    out[48..52].copy_from_slice(&params.z_origin_raw.to_le_bytes());
    out[52..56].copy_from_slice(&params.z_span_raw.max(1).to_le_bytes());
    out[56..64].copy_from_slice(&0u64.to_le_bytes());
    let hcrc = crc32(&out[0..L2G2_HEADER_LEN]);
    out[24..28].copy_from_slice(&hcrc.to_le_bytes());

    out
}

/// Strictly verifies header, dual CRC-32 checksums, directory ordering, alignment,
/// non-overlap, uniqueness, and per-section CRC-32 checksums.
pub fn parse_and_verify_container(bytes: &[u8]) -> Result<VerifiedContainer> {
    if bytes.len() < L2G2_HEADER_LEN {
        return Err(L2g2Error::format(format!(
            "L2G2 buffer too short: {} bytes",
            bytes.len()
        )));
    }
    if bytes[0..4] != L2G2_MAGIC {
        return Err(L2g2Error::format("L2G2 invalid magic"));
    }
    let stored_hcrc = read_u32(bytes, 24)?;
    let mut hdr_copy = [0u8; L2G2_HEADER_LEN];
    hdr_copy.copy_from_slice(&bytes[0..L2G2_HEADER_LEN]);
    hdr_copy[24..28].copy_from_slice(&0u32.to_le_bytes());
    let actual_hcrc = crc32(&hdr_copy);
    if stored_hcrc != actual_hcrc {
        return Err(L2g2Error::CrcMismatch {
            scope: "header",
            expected: stored_hcrc,
            actual: actual_hcrc,
        });
    }

    let schema_major = read_u16(bytes, 4)?;
    let schema_minor = read_u16(bytes, 6)?;
    if schema_major != L2G2_SCHEMA_MAJOR {
        return Err(L2g2Error::format(format!(
            "L2G2 unsupported schema_major {schema_major} (expected {L2G2_SCHEMA_MAJOR})"
        )));
    }
    let header_flags = read_u16(bytes, 8)?;
    if header_flags != 0 {
        return Err(L2g2Error::format(format!(
            "L2G2 unsupported header_flags {header_flags:#06x}"
        )));
    }
    let rx = bytes[10];
    let ry = bytes[11];
    let z_frame = ZFrame::from_u8(bytes[12])?;
    let compression = bytes[13];
    if compression != 0 {
        return Err(L2g2Error::format(format!(
            "L2G2 unsupported compression {compression}"
        )));
    }
    let cs = bytes[14];
    let ch = bytes[15];
    if !matches!(cs, 4 | 8 | 16) || !matches!(ch, 1 | 2 | 4) {
        return Err(L2g2Error::format(format!(
            "L2G2 invalid cs={cs} ch={ch}"
        )));
    }
    let max_slope_deg_x100 = read_u16(bytes, 16)?;
    let min_clearance_u = read_u16(bytes, 18)?;
    let section_count = read_u16(bytes, 20)?;
    let reserved0 = read_u16(bytes, 22)?;
    if reserved0 != 0 {
        return Err(L2g2Error::format(format!(
            "L2G2 non-zero reserved0: {reserved0}"
        )));
    }
    let payload_crc32 = read_u32(bytes, 28)?;
    let total_file_len = read_u64(bytes, 32)?;
    if total_file_len != bytes.len() as u64 {
        return Err(L2g2Error::format(format!(
            "L2G2 total_file_len {total_file_len} != actual {}",
            bytes.len()
        )));
    }
    let world_min_x = read_i32(bytes, 40)?;
    let world_min_y = read_i32(bytes, 44)?;
    let expected_wx = (i32::from(rx) - 20) * REGION_WORLD_SIZE;
    let expected_wy = (i32::from(ry) - 18) * REGION_WORLD_SIZE;
    if world_min_x != expected_wx || world_min_y != expected_wy {
        return Err(L2g2Error::format(format!(
            "L2G2 world origin ({world_min_x}, {world_min_y}) != expected ({expected_wx}, {expected_wy})"
        )));
    }
    let z_origin_raw = read_i32(bytes, 48)?;
    let z_span_raw = read_u32(bytes, 52)?;
    if z_span_raw == 0 {
        return Err(L2g2Error::format("L2G2 z_span_raw must be > 0"));
    }
    let reserved1 = read_u64(bytes, 56)?;
    if reserved1 != 0 {
        return Err(L2g2Error::format(format!(
            "L2G2 non-zero reserved1: {reserved1}"
        )));
    }

    let dir_bytes = (section_count as usize)
        .checked_mul(L2G2_DIR_ENTRY_LEN)
        .ok_or_else(|| L2g2Error::format("L2G2 directory size overflow"))?;
    let dir_end = L2G2_HEADER_LEN
        .checked_add(dir_bytes)
        .ok_or_else(|| L2g2Error::format("L2G2 dir_end overflow"))?;
    if dir_end > bytes.len() {
        return Err(L2g2Error::format("L2G2 directory exceeds file length"));
    }

    let actual_payload_crc = crc32(&bytes[dir_end..]);
    if actual_payload_crc != payload_crc32 {
        return Err(L2g2Error::CrcMismatch {
            scope: "payload",
            expected: payload_crc32,
            actual: actual_payload_crc,
        });
    }

    let mut sections = Vec::with_capacity(section_count as usize);
    let mut seen_kinds: HashSet<u16> = HashSet::with_capacity(section_count as usize);
    let mut prev_end = dir_end as u64;

    for i in 0..section_count as usize {
        let p = L2G2_HEADER_LEN + i * L2G2_DIR_ENTRY_LEN;
        let entry = SectionDirEntry {
            kind: read_u16(bytes, p)?,
            flags: read_u16(bytes, p + 2)?,
            crc32: read_u32(bytes, p + 4)?,
            offset: read_u64(bytes, p + 8)?,
            stored_len: read_u32(bytes, p + 16)?,
            decoded_len: read_u32(bytes, p + 20)?,
        };
        if (entry.flags & !SEC_KNOWN_FLAGS) != 0 {
            return Err(L2g2Error::format(format!(
                "L2G2 section {:#06x} unknown flags {:#06x}",
                entry.kind, entry.flags
            )));
        }
        if (entry.flags & SEC_FLAG_COMPRESSED) != 0 {
            return Err(L2g2Error::format(format!(
                "L2G2 section {:#06x} compressed flag set under compression=0",
                entry.kind
            )));
        }
        if entry.stored_len != entry.decoded_len {
            return Err(L2g2Error::format(format!(
                "L2G2 section {:#06x} stored_len {} != decoded_len {}",
                entry.kind, entry.stored_len, entry.decoded_len
            )));
        }
        if !seen_kinds.insert(entry.kind) {
            return Err(L2g2Error::format(format!(
                "L2G2 duplicate section kind {:#06x}",
                entry.kind
            )));
        }
        if !entry.offset.is_multiple_of(L2G2_SECTION_ALIGN as u64) {
            return Err(L2g2Error::format(format!(
                "L2G2 section {:#06x} offset {} not 8-byte aligned",
                entry.kind, entry.offset
            )));
        }
        let end = entry
            .offset
            .checked_add(u64::from(entry.stored_len))
            .ok_or_else(|| L2g2Error::format("L2G2 section range overflow"))?;
        if entry.offset < dir_end as u64 || end > bytes.len() as u64 {
            return Err(L2g2Error::format(format!(
                "L2G2 section {:#06x} range out of bounds",
                entry.kind
            )));
        }
        if entry.offset < prev_end {
            return Err(L2g2Error::format(format!(
                "L2G2 directory entries unsorted or overlapping at section {:#06x}",
                entry.kind
            )));
        }
        prev_end = end;

        let payload = &bytes[entry.offset as usize..end as usize];
        let actual_scrc = crc32(payload);
        if actual_scrc != entry.crc32 {
            return Err(L2g2Error::format(format!(
                "L2G2 section {:#06x} CRC32 mismatch: expected {:#010x}, got {actual_scrc:#010x}",
                entry.kind, entry.crc32
            )));
        }
        sections.push(entry);
    }

    Ok(VerifiedContainer {
        header: L2g2Header {
            schema_major,
            schema_minor,
            header_flags,
            rx,
            ry,
            z_frame,
            compression,
            cs,
            ch,
            max_slope_deg_x100,
            min_clearance_u,
            section_count,
            header_crc32: stored_hcrc,
            payload_crc32,
            total_file_len,
            world_min_x,
            world_min_y,
            z_origin_raw,
            z_span_raw,
        },
        sections,
        dir_end,
    })
}

/// Loaded runtime `L2G2` v1.0 region (`STATIC_LOS_BVH` required, `NAVMESH` standard,
/// `SPAN_GRID` optional and omitted from default runtime packs).
#[derive(Clone, Debug)]
pub struct L2g2Region {
    header: L2g2Header,
    sections: Vec<SectionDirEntry>,
    bvh: BvhData,
    navmesh: Option<NavMeshData>,
    water_volumes_raw: Option<Vec<u8>>,
    metadata_json: Option<Vec<u8>>,
}

impl L2g2Region {
    /// Strictly decodes an `L2G2` v1.0 runtime region, failing closed unless `z_frame == RawUe2`.
    #[inline]
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        Self::from_bytes_expecting_frame(bytes, ZFrame::RawUe2)
    }

    /// Strictly decodes an `L2G2` v1.0 runtime region, verifying `z_frame == expected`.
    pub fn from_bytes_expecting_frame(bytes: &[u8], expected: ZFrame) -> Result<Self> {
        let verified = parse_and_verify_container(bytes)?;
        if verified.header.z_frame != expected {
            return Err(L2g2Error::FrameMismatch {
                expected,
                actual: verified.header.z_frame,
            });
        }

        let mut bvh_opt: Option<BvhData> = None;
        let mut navmesh_opt: Option<NavMeshData> = None;
        let mut water_opt: Option<Vec<u8>> = None;
        let mut meta_opt: Option<Vec<u8>> = None;

        for entry in &verified.sections {
            let start = entry.offset as usize;
            let end = start + entry.stored_len as usize;
            let payload = &bytes[start..end];
            match entry.kind {
                SECTION_KIND_SPAN_GRID => {
                    // Optional in runtime packs; do not inflate resident RAM by keeping raw 8u spans.
                }
                SECTION_KIND_STATIC_LOS_BVH => {
                    bvh_opt = Some(BvhData::decode_payload(payload)?);
                }
                SECTION_KIND_NAVMESH => {
                    navmesh_opt = Some(NavMeshData::decode_payload(payload)?);
                }
                SECTION_KIND_WATER_VOLUMES => {
                    water_opt = Some(payload.to_vec());
                }
                SECTION_KIND_METADATA_JSON => {
                    meta_opt = Some(payload.to_vec());
                }
                unknown => {
                    if (entry.flags & SEC_FLAG_REQUIRED) != 0 {
                        return Err(L2g2Error::UnsupportedSection(unknown));
                    }
                    // Unknown OPTIONAL section safely skipped.
                }
            }
        }

        let bvh = bvh_opt
            .ok_or_else(|| L2g2Error::format("L2G2 missing required STATIC_LOS_BVH section"))?;

        Ok(Self {
            header: verified.header,
            sections: verified.sections,
            bvh,
            navmesh: navmesh_opt,
            water_volumes_raw: water_opt,
            metadata_json: meta_opt,
        })
    }

    /// Reads an `.l2g2` file safely with a [`MAX_REGION_BYTES`] guard before and after reading.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let meta = fs::metadata(path)?;
        if meta.len() > MAX_REGION_BYTES {
            return Err(L2g2Error::FileTooLarge {
                len: meta.len(),
                max: MAX_REGION_BYTES,
            });
        }
        let bytes = fs::read(path)?;
        if bytes.len() as u64 > MAX_REGION_BYTES {
            return Err(L2g2Error::FileTooLarge {
                len: bytes.len() as u64,
                max: MAX_REGION_BYTES,
            });
        }
        Self::from_bytes(&bytes)
    }

    // --- Metadata & inspection accessors ---

    #[inline]
    pub fn header(&self) -> &L2g2Header {
        &self.header
    }

    #[inline]
    pub fn rx(&self) -> u8 {
        self.header.rx
    }

    #[inline]
    pub fn ry(&self) -> u8 {
        self.header.ry
    }

    #[inline]
    pub fn world_min_x(&self) -> i32 {
        self.header.world_min_x
    }

    #[inline]
    pub fn world_min_y(&self) -> i32 {
        self.header.world_min_y
    }

    #[inline]
    pub fn z_frame(&self) -> ZFrame {
        self.header.z_frame
    }

    #[inline]
    pub fn sections(&self) -> &[SectionDirEntry] {
        &self.sections
    }

    #[inline]
    pub fn section_entry(&self, kind: u16) -> Option<SectionDirEntry> {
        self.sections.iter().copied().find(|e| e.kind == kind)
    }

    #[inline]
    pub fn has_span_grid(&self) -> bool {
        self.sections
            .iter()
            .any(|e| e.kind == SECTION_KIND_SPAN_GRID)
    }

    #[inline]
    pub fn bvh(&self) -> &BvhData {
        &self.bvh
    }

    #[inline]
    pub fn bvh_stats(&self) -> BvhStats {
        self.bvh.stats()
    }

    #[inline]
    pub fn navmesh(&self) -> Option<&NavMeshData> {
        self.navmesh.as_ref()
    }

    #[inline]
    pub fn water_volumes_raw(&self) -> Option<&[u8]> {
        self.water_volumes_raw.as_deref()
    }

    #[inline]
    pub fn metadata_json(&self) -> Option<&[u8]> {
        self.metadata_json.as_deref()
    }

    #[inline]
    pub fn ram_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.sections.capacity() * std::mem::size_of::<SectionDirEntry>()
            + self.bvh.ram_bytes()
            + self.navmesh.as_ref().map_or(0, NavMeshData::ram_bytes)
            + self.water_volumes_raw.as_ref().map_or(0, Vec::len)
            + self.metadata_json.as_ref().map_or(0, Vec::len)
    }

    #[inline]
    pub fn pick_poly_raw(&self, pos_raw: [f32; 3], radius: f32) -> Option<u32> {
        self.navmesh.as_ref()?.pick_poly_raw(pos_raw, radius)
    }

    #[inline]
    pub fn poly_info(&self, poly_id: u32) -> Option<PolyInfo> {
        self.navmesh.as_ref()?.poly_info(poly_id)
    }

    // --- RawUe2 query API ---

    /// Segment raycast returning closest hit in `RawUe2` coordinates (0 heap allocations).
    #[inline]
    pub fn raycast_raw(&self, from_raw: [f32; 3], to_raw: [f32; 3]) -> Option<RayHit> {
        self.bvh.raycast_segment(from_raw, to_raw)
    }

    /// Directional raycast returning closest hit in `RawUe2` coordinates (0 heap allocations).
    #[inline]
    pub fn raycast_dir_raw(
        &self,
        origin_raw: [f32; 3],
        dir: [f32; 3],
        t_min: f32,
        t_max: f32,
    ) -> Option<RayHit> {
        self.bvh.raycast(origin_raw, dir, t_min, t_max)
    }

    /// Line-of-sight check between `from_raw` and `to_raw` shifted upward by `eye_offset`
    /// (0 heap allocations, stack `[u32; 64]`).
    #[inline]
    pub fn has_line_of_sight_raw(
        &self,
        from_raw: [f32; 3],
        to_raw: [f32; 3],
        eye_offset: f32,
    ) -> bool {
        let a = [from_raw[0], from_raw[1], from_raw[2] + eye_offset];
        let b = [to_raw[0], to_raw[1], to_raw[2] + eye_offset];
        self.bvh.has_line_of_sight(a, b)
    }

    /// Upward ceiling check matching open-sky semantics (`skill 2025`, 0 heap allocations).
    #[inline]
    pub fn has_ceiling_within_raw(&self, pos_raw: [f32; 3], max_dist: f32) -> bool {
        self.bvh
            .has_ceiling_within(pos_raw[0], pos_raw[1], pos_raw[2], max_dist)
    }

    /// Classifies a BVH hit point using `NAVMESH` (when present) or surface slope fallback.
    fn classify_hit_point(&self, hit: RayHit) -> SurfaceTag {
        if let Some(nm) = &self.navmesh
            && let Some(pid) = nm.find_poly_containing_xy_near_z(hit.point, NAVMESH_SURFACE_Z_TOL_UE2)
            && let Ok(tag) = SurfaceTag::from_u8(nm.poly_meta[pid as usize].surface_tag)
        {
            return tag;
        }
        // Any hit not matched to a walkable/ramp/bridge/water_bed NavMesh polygon is non-navigable.
        if hit.normal[2].abs() < STEEP_ROOF_NZ_LIMIT {
            SurfaceTag::Roof
        } else {
            SurfaceTag::DetachedFlat
        }
    }

    /// Snaps a `NavMesh` sample Z onto the nearby upward-facing BVH floor surface
    /// within `±12u` so upward headroom rays do not self-intersect a slightly higher
    /// threshold/step triangle beneath the player's feet.
    pub fn snap_to_local_bvh_floor_raw(&self, pos_raw: [f32; 3]) -> f32 {
        if let Some(hit) = self.bvh.raycast(
            [pos_raw[0], pos_raw[1], pos_raw[2] + 12.0],
            [0.0, 0.0, -1.0],
            0.0,
            24.0,
        ) && hit.normal[2] > 0.5
        {
            return hit.point[2];
        }
        pos_raw[2]
    }

    /// Returns `true` when `pt_raw` (sampled from `NavMesh`) has at least
    /// `min_clearance` vertical headroom above the local BVH floor surface.
    #[inline]
    pub fn has_headroom_at_navmesh_point_raw(&self, pt_raw: [f32; 3], min_clearance: f32) -> bool {
        if min_clearance <= 0.0 {
            return true;
        }
        let base_z = self.snap_to_local_bvh_floor_raw(pt_raw);
        !self.has_ceiling_within_raw([pt_raw[0], pt_raw[1], base_z], min_clearance)
    }

    /// Finds floor Z and [`SurfaceTag`] at `(x, y)` probing downward from `hint_raw_z + max_probe_up`.
    ///
    /// Falls back to a containing walkable `NavMesh` polygon near `hint_raw_z` when:
    /// - the first BVH hit is a non-walkable overhead surface (`Roof` / `DetachedFlat`)
    ///   well above `hint_raw_z` (`> +12u`), preventing low lintels from masking the floor, or
    /// - the point vertical BVH ray slips through a narrow seam (e.g. bridge deck edge)
    ///   and strikes terrain far below (`< nm_z - NAVMESH_SURFACE_Z_TOL_UE2`).
    pub fn floor_z_raw(
        &self,
        x: f32,
        y: f32,
        hint_raw_z: f32,
        max_probe_up: f32,
    ) -> Option<(f32, SurfaceTag)> {
        let probe_up = max_probe_up.max(0.0);
        let top_z = hint_raw_z + probe_up;
        let max_drop = (top_z - self.bvh.origin_min[2] + 32.0).max(2000.0);
        if let Some(hit) = self.bvh.raycast([x, y, top_z], [0.0, 0.0, -1.0], 0.0, max_drop) {
            let tag = self.classify_hit_point(hit);
            if let Some(nm) = &self.navmesh
                && let Some(pid) =
                    nm.find_poly_containing_xy_near_z([x, y, hint_raw_z], probe_up.max(32.0))
                && let Ok(nm_tag) = SurfaceTag::from_u8(nm.poly_meta[pid as usize].surface_tag)
                && nm_tag.is_walkable()
            {
                let nm_z = nm.poly_z_at_xy(pid, x, y);
                if !tag.is_walkable()
                    && hit.point[2] > hint_raw_z + 12.0
                    && (nm_z - hint_raw_z).abs() < (hit.point[2] - hint_raw_z).abs()
                {
                    let sub_top = (nm_z + 12.0).min(hit.point[2] - 0.5);
                    if sub_top > self.bvh.origin_min[2]
                        && let Some(sub_hit) = self.bvh.raycast(
                            [x, y, sub_top],
                            [0.0, 0.0, -1.0],
                            0.0,
                            (sub_top - self.bvh.origin_min[2] + 32.0).max(128.0),
                        )
                        && (sub_hit.point[2] - nm_z).abs() <= NAVMESH_SURFACE_Z_TOL_UE2
                    {
                        return Some((sub_hit.point[2], nm_tag));
                    }
                    return Some((nm_z, nm_tag));
                }
                if hit.point[2] < nm_z - NAVMESH_SURFACE_Z_TOL_UE2 {
                    return Some((nm_z, nm_tag));
                }
            }
            return Some((hit.point[2], tag));
        }
        let nm = self.navmesh.as_ref()?;
        let pid = nm.find_poly_containing_xy_near_z([x, y, hint_raw_z], probe_up.max(64.0))?;
        let tag = SurfaceTag::from_u8(nm.poly_meta[pid as usize].surface_tag).ok()?;
        let z = nm.poly_z_at_xy(pid, x, y);
        Some((z, tag))
    }

    /// Computes safe wyvern dismount landing in `RawUe2` coordinates.
    ///
    /// Strictly rejects `Roof`, `DetachedFlat`, and `WaterBed` directly beneath `pos_raw`,
    /// searching nearby walkable `NavMesh` polygons within `search_radius` for `Relocate`,
    /// or returning `Deny` when none exist.
    pub fn safe_dismount_landing_raw(
        &self,
        pos_raw: [f32; 3],
        min_clearance: f32,
        search_radius: f32,
    ) -> DismountOutcome {
        let enforce_component = self
            .navmesh
            .as_ref()
            .is_some_and(|nm| nm.poly_count() >= MIN_RELOCATE_COMPONENT_POLYS);
        let max_drop = (pos_raw[2] + 2.0 - self.bvh.origin_min[2] + 32.0).max(2000.0);
        if let Some(hit) = self
            .bvh
            .raycast([pos_raw[0], pos_raw[1], pos_raw[2] + 2.0], [0.0, 0.0, -1.0], 0.0, max_drop)
        {
            // Direct landing is allowed only when matched strictly to a safe NavMesh polygon
            // (never Roof, DetachedFlat, WaterBed, or isolated roof-edge islands on full regions)
            // with adequate headroom.
            if let Some(nm) = &self.navmesh
                && let Some(pid) =
                    nm.find_poly_containing_xy_near_z(hit.point, NAVMESH_SURFACE_Z_TOL_UE2)
                && let Ok(tag) = SurfaceTag::from_u8(nm.poly_meta[pid as usize].surface_tag)
                && tag.is_safe_landing()
                && (!enforce_component
                    || nm.is_in_safe_component(pid, MIN_RELOCATE_COMPONENT_POLYS))
                && (min_clearance <= 0.0 || !self.has_ceiling_within_raw(hit.point, min_clearance))
            {
                return DismountOutcome::Allow {
                    z: hit.point[2],
                    tag,
                };
            }
        }

        if search_radius > 0.0
            && let Some(nm) = &self.navmesh
        {
            for (pid, pt, tag, _score) in nm.collect_polys_in_radius(pos_raw, search_radius) {
                if !tag.is_safe_landing() {
                    continue;
                }
                if enforce_component
                    && !nm.is_in_safe_component(pid, MIN_RELOCATE_COMPONENT_POLYS)
                {
                    continue;
                }
                if !self.has_headroom_at_navmesh_point_raw(pt, min_clearance) {
                    continue;
                }
                return DismountOutcome::Relocate {
                    x: pt[0],
                    y: pt[1],
                    z: pt[2],
                    tag,
                };
            }
        }
        DismountOutcome::Deny
    }

    /// Runs multi-layer A* + SSFA funnel pathfinding in `RawUe2` coordinates.
    #[inline]
    pub fn find_path_detailed_raw(
        &self,
        from_raw: [f32; 3],
        to_raw: [f32; 3],
        min_clearance: f32,
        max_nodes: usize,
    ) -> Option<NavPathResult> {
        self.find_path_detailed_with_edge_filter_raw(
            from_raw,
            to_raw,
            min_clearance,
            max_nodes,
            |_, _| true,
        )
    }

    /// Runs multi-layer A* + SSFA funnel pathfinding in `RawUe2` coordinates with a
    /// directed-edge predicate (used to detour around dynamic doors/obstacles).
    pub fn find_path_detailed_with_edge_filter_raw<F>(
        &self,
        from_raw: [f32; 3],
        to_raw: [f32; 3],
        min_clearance: f32,
        max_nodes: usize,
        allow_edge: F,
    ) -> Option<NavPathResult>
    where
        F: FnMut([f32; 3], [f32; 3]) -> bool,
    {
        let nm = self.navmesh.as_ref()?;
        if min_clearance <= f32::from(nm.min_clearance) {
            return nm.find_path_with_filters(from_raw, to_raw, max_nodes, |_| true, allow_edge);
        }
        // Caller requested taller clearance than baked into RNM1; verify via live BVH ceiling rays.
        if self.has_ceiling_within_raw(from_raw, min_clearance)
            || self.has_ceiling_within_raw(to_raw, min_clearance)
        {
            return None;
        }
        nm.find_path_with_filters(
            from_raw,
            to_raw,
            max_nodes,
            |pid| {
                let c = nm.poly_centroid(pid);
                !self.has_ceiling_within_raw(c, min_clearance)
            },
            allow_edge,
        )
    }

    /// Runs multi-layer A* + SSFA funnel pathfinding returning raw UE2 waypoints.
    #[inline]
    pub fn find_path_raw(
        &self,
        from_raw: [f32; 3],
        to_raw: [f32; 3],
        min_clearance: f32,
        max_nodes: usize,
    ) -> Option<Vec<[f32; 3]>> {
        Some(
            self.find_path_detailed_raw(from_raw, to_raw, min_clearance, max_nodes)?
                .waypoints,
        )
    }

    /// Checks whether a straight line walk from `from_raw` to `to_raw` stays continuously
    /// on walkable `NavMesh` polygons with adequate headroom and unobstructed BVH LOS.
    pub fn can_walk_straight_raw(
        &self,
        from_raw: [f32; 3],
        to_raw: [f32; 3],
        min_clearance: f32,
    ) -> bool {
        self.walk_straight_end_raw(from_raw, to_raw, min_clearance).0
    }

    /// Traces a straight-line walk in `RawUe2` coordinates, returning `(reached, stop_point_raw)`.
    pub fn walk_straight_end_raw(
        &self,
        from_raw: [f32; 3],
        to_raw: [f32; 3],
        min_clearance: f32,
    ) -> (bool, [f32; 3]) {
        let Some(nm) = &self.navmesh else {
            return (false, from_raw);
        };
        let dx = to_raw[0] - from_raw[0];
        let dy = to_raw[1] - from_raw[1];
        let horiz = dx.hypot(dy);
        let step = f32::from(nm.cs).max(8.0);
        let steps = (horiz / step).ceil().max(1.0) as usize;
        let max_step_dz = f32::from(nm.max_climb).max(20.0) + step;

        let mut prev_z = from_raw[2];
        let mut last_ok = from_raw;
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            let px = from_raw[0] + dx * t;
            let py = from_raw[1] + dy * t;
            let hint_z = from_raw[2] + (to_raw[2] - from_raw[2]) * t;
            let Some(pid) = nm.find_poly_containing_xy_near_z([px, py, prev_z], max_step_dz)
                .or_else(|| nm.find_poly_containing_xy_near_z([px, py, hint_z], max_step_dz))
            else {
                return (false, last_ok);
            };
            let Ok(tag) = SurfaceTag::from_u8(nm.poly_meta[pid as usize].surface_tag) else {
                return (false, last_ok);
            };
            if !tag.is_walkable() {
                return (false, last_ok);
            }
            let z = nm.poly_z_at_xy(pid, px, py);
            if i > 0 && (z - prev_z).abs() > max_step_dz {
                return (false, last_ok);
            }
            if min_clearance > 0.0
                && (min_clearance > f32::from(nm.min_clearance) || i == 0 || i == steps)
                && !self.has_headroom_at_navmesh_point_raw([px, py, z], min_clearance)
            {
                return (false, last_ok);
            }
            prev_z = z;
            last_ok = [px, py, z];
        }

        let probe_h = (min_clearance * 0.5).clamp(4.0, 24.0);
        let a = [from_raw[0], from_raw[1], from_raw[2] + probe_h];
        let b = [to_raw[0], to_raw[1], to_raw[2] + probe_h];
        if let Some(hit) = self.bvh.raycast_segment(a, b) {
            let seg_len = (dx * dx + dy * dy + (to_raw[2] - from_raw[2]).powi(2)).sqrt();
            let safe_t = if seg_len > 1e-4 {
                ((hit.t - step.min(hit.t)).max(0.0) / seg_len).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let stop_x = from_raw[0] + dx * safe_t;
            let stop_y = from_raw[1] + dy * safe_t;
            let hint_z = from_raw[2] + (to_raw[2] - from_raw[2]) * safe_t;
            let stop_z = nm
                .find_poly_containing_xy_near_z([stop_x, stop_y, hint_z], max_step_dz)
                .map_or(from_raw[2], |pid| nm.poly_z_at_xy(pid, stop_x, stop_y));
            return (false, [stop_x, stop_y, stop_z]);
        }
        (true, last_ok)
    }

    /// Returns the nearest walkable point in `RawUe2` coordinates within `radius` (and `min_clearance`).
    pub fn nearest_walkable_point_raw(
        &self,
        pos_raw: [f32; 3],
        radius: f32,
        min_clearance: f32,
    ) -> Option<[f32; 3]> {
        let nm = self.navmesh.as_ref()?;
        for (_pid, pt, tag, _score) in nm.collect_polys_in_radius(pos_raw, radius) {
            if !tag.is_walkable() {
                continue;
            }
            if !self.has_headroom_at_navmesh_point_raw(pt, min_clearance) {
                continue;
            }
            return Some(pt);
        }
        None
    }

    // --- Server-frame convenience wrappers (`server_z = raw_z + 26.0`) ---

    #[inline]
    pub fn floor_z_server(
        &self,
        x: f32,
        y: f32,
        hint_server_z: f32,
        max_probe_up: f32,
    ) -> Option<(f32, SurfaceTag)> {
        let (raw_z, tag) =
            self.floor_z_raw(x, y, server_to_raw_z(hint_server_z), max_probe_up)?;
        Some((raw_to_server_z(raw_z), tag))
    }

    #[inline]
    pub fn raycast_server(&self, from_server: [f32; 3], to_server: [f32; 3]) -> Option<RayHit> {
        let mut hit = self.raycast_raw(
            [from_server[0], from_server[1], server_to_raw_z(from_server[2])],
            [to_server[0], to_server[1], server_to_raw_z(to_server[2])],
        )?;
        hit.point[2] = raw_to_server_z(hit.point[2]);
        Some(hit)
    }

    #[inline]
    pub fn has_line_of_sight_server(
        &self,
        from_server: [f32; 3],
        to_server: [f32; 3],
        eye_offset: f32,
    ) -> bool {
        self.has_line_of_sight_raw(
            [from_server[0], from_server[1], server_to_raw_z(from_server[2])],
            [to_server[0], to_server[1], server_to_raw_z(to_server[2])],
            eye_offset,
        )
    }

    #[inline]
    pub fn has_ceiling_within_server(&self, pos_server: [f32; 3], max_dist: f32) -> bool {
        self.has_ceiling_within_raw(
            [pos_server[0], pos_server[1], server_to_raw_z(pos_server[2])],
            max_dist,
        )
    }

    #[inline]
    pub fn safe_dismount_landing_server(
        &self,
        pos_server: [f32; 3],
        min_clearance: f32,
        search_radius: f32,
    ) -> DismountOutcome {
        match self.safe_dismount_landing_raw(
            [pos_server[0], pos_server[1], server_to_raw_z(pos_server[2])],
            min_clearance,
            search_radius,
        ) {
            DismountOutcome::Allow { z, tag } => DismountOutcome::Allow {
                z: raw_to_server_z(z),
                tag,
            },
            DismountOutcome::Relocate { x, y, z, tag } => DismountOutcome::Relocate {
                x,
                y,
                z: raw_to_server_z(z),
                tag,
            },
            DismountOutcome::Deny => DismountOutcome::Deny,
        }
    }

    #[inline]
    pub fn find_path_server(
        &self,
        from_server: [f32; 3],
        to_server: [f32; 3],
        min_clearance: f32,
        max_nodes: usize,
    ) -> Option<Vec<[f32; 3]>> {
        self.find_path_with_edge_filter_server(
            from_server,
            to_server,
            min_clearance,
            max_nodes,
            |_, _| true,
        )
    }

    /// Runs server-frame pathfinding with a directed-edge predicate evaluated in
    /// server standing space (`server_z = raw_z + SERVER_Z_OFFSET`).
    #[inline]
    pub fn find_path_with_edge_filter_server<F>(
        &self,
        from_server: [f32; 3],
        to_server: [f32; 3],
        min_clearance: f32,
        max_nodes: usize,
        mut allow_edge: F,
    ) -> Option<Vec<[f32; 3]>>
    where
        F: FnMut([f32; 3], [f32; 3]) -> bool,
    {
        let mut res = self.find_path_detailed_with_edge_filter_raw(
            [from_server[0], from_server[1], server_to_raw_z(from_server[2])],
            [to_server[0], to_server[1], server_to_raw_z(to_server[2])],
            min_clearance,
            max_nodes,
            |a_raw, b_raw| {
                allow_edge(
                    [a_raw[0], a_raw[1], raw_to_server_z(a_raw[2])],
                    [b_raw[0], b_raw[1], raw_to_server_z(b_raw[2])],
                )
            },
        )?;
        for p in &mut res.waypoints {
            p[2] = raw_to_server_z(p[2]);
        }
        Some(res.waypoints)
    }

    #[inline]
    pub fn can_walk_straight_server(
        &self,
        from_server: [f32; 3],
        to_server: [f32; 3],
        min_clearance: f32,
    ) -> bool {
        self.can_walk_straight_raw(
            [from_server[0], from_server[1], server_to_raw_z(from_server[2])],
            [to_server[0], to_server[1], server_to_raw_z(to_server[2])],
            min_clearance,
        )
    }

    #[inline]
    pub fn walk_straight_end_server(
        &self,
        from_server: [f32; 3],
        to_server: [f32; 3],
        min_clearance: f32,
    ) -> (bool, [f32; 3]) {
        let (reached, mut end_raw) = self.walk_straight_end_raw(
            [from_server[0], from_server[1], server_to_raw_z(from_server[2])],
            [to_server[0], to_server[1], server_to_raw_z(to_server[2])],
            min_clearance,
        );
        end_raw[2] = raw_to_server_z(end_raw[2]);
        (reached, end_raw)
    }

    #[inline]
    pub fn nearest_walkable_point_server(
        &self,
        pos_server: [f32; 3],
        radius: f32,
        min_clearance: f32,
    ) -> Option<[f32; 3]> {
        let mut p = self.nearest_walkable_point_raw(
            [pos_server[0], pos_server[1], server_to_raw_z(pos_server[2])],
            radius,
            min_clearance,
        )?;
        p[2] = raw_to_server_z(p[2]);
        Some(p)
    }
}
