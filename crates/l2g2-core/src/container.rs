//! `L2G2` v1.0 container codec (`64 B` header, `24 B` directory, `8 B` alignment, dual CRC32)
//! and runtime [`L2g2Region`] query engine.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use crate::bvh::{BvhData, BvhStats};
use crate::crc32::crc32;
use crate::detail::{DETAIL_DEFAULT_DRAPE_EPS_U, NavMeshDetail};
use crate::drops::DropLinksData;
use crate::error::{L2g2Error, Result};
use crate::navmesh::{
    MIN_RELOCATE_COMPONENT_POLYS, NavMeshData, NavPathResult, NavPathSummary, PolyInfo,
    PolySourceKind, QueryScratch, dist3,
};
use crate::types::{
    DismountOutcome, L2G2_DIR_ENTRY_LEN, L2G2_HEADER_LEN, L2G2_MAGIC, L2G2_SCHEMA_MAJOR,
    L2G2_SECTION_ALIGN, MAX_REGION_BYTES, REGION_WORLD_SIZE, RayHit,
    SEC_FLAG_COMPRESSED, SEC_FLAG_REQUIRED, SEC_KNOWN_FLAGS, SECTION_KIND_DROP_LINKS,
    SECTION_KIND_METADATA_JSON, SECTION_KIND_NAVMESH, SECTION_KIND_NAVMESH_DETAIL,
    SECTION_KIND_SPAN_GRID, SECTION_KIND_STATIC_LOS_BVH, SECTION_KIND_WATER_VOLUMES,
    SectionDirEntry, SurfaceTag, ZFrame, align_up, raw_to_server_z, read_i32, read_u16, read_u32,
    read_u64, server_to_raw_z,
};
use crate::water::{WaterKind, WaterVolumesData};

/// Maximum vertical gap (UE2 units) between a BVH surface hit and a `NavMesh` polygon
/// for matching the hit to a walkable/ramp/bridge polygon (`< min_clearance = 46u`).
const NAVMESH_SURFACE_Z_TOL_UE2: f32 = 20.0;
/// Maximum upward chord-bow gap (UE2 units) allowed for sole-upward `Terrain`/`Walkable`
/// fallback matching when `RDM1` is absent and a simplified terrain quad bows above `20u..28u`.
const BOWED_TERRAIN_MAX_GAP_UE2: f32 = 64.0;
/// Minimum upward normal Z required for sole-upward bowed-terrain fallback (rejects cliffs/walls).
const BOWED_TERRAIN_MIN_NORMAL_Z: f32 = 0.70;
/// Maximum consecutive non-upward (`!(normal[2] > 0.0)`) hits skipped while probing
/// downward in [`L2g2Region::floor_z_raw`].
const FLOOR_RAY_MAX_SKIP_HITS: usize = 32;
/// Expanding `(half_xy, half_z)` tiers for [`L2g2Region::recover_off_mesh_raw`].
pub const OFF_MESH_RECOVERY_TIERS: [(f32, f32); 3] =
    [(32.0, 48.0), (128.0, 96.0), (384.0, 192.0)];

/// Result of bounded 3-tier off-mesh recovery (`recover_off_mesh_raw` / `recover_off_mesh_server`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OffMeshRecovery {
    pub poly_id: u32,
    pub pos: [f32; 3],
    pub tag: SurfaceTag,
    pub tier: u8,
}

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
    navmesh_detail: Option<NavMeshDetail>,
    drop_links: Option<DropLinksData>,
    water_volumes: Option<WaterVolumesData>,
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
        let mut navmesh_crc32_opt: Option<u32> = None;
        let mut navmesh_detail_opt: Option<NavMeshDetail> = None;
        let mut drop_links_opt: Option<DropLinksData> = None;
        let mut water_parsed_opt: Option<WaterVolumesData> = None;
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
                    navmesh_crc32_opt = Some(entry.crc32);
                }
                SECTION_KIND_NAVMESH_DETAIL => {
                    navmesh_detail_opt = Some(NavMeshDetail::decode_payload(payload)?);
                }
                SECTION_KIND_DROP_LINKS => {
                    drop_links_opt = Some(DropLinksData::decode_payload(payload)?);
                }
                SECTION_KIND_WATER_VOLUMES => {
                    water_parsed_opt = Some(WaterVolumesData::decode_payload(payload)?);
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

        if let Some(detail) = &navmesh_detail_opt {
            let (Some(nm), Some(nm_crc)) = (&navmesh_opt, navmesh_crc32_opt) else {
                return Err(L2g2Error::format(
                    "L2G2 contains NAVMESH_DETAIL (RDM1) without NAVMESH (RNM1)",
                ));
            };
            detail.validate_against_rnm1_crc(nm.poly_count(), nm_crc)?;
        }

        if let Some(drops) = &drop_links_opt {
            let (Some(nm), Some(nm_crc)) = (&navmesh_opt, navmesh_crc32_opt) else {
                return Err(L2g2Error::format(
                    "L2G2 contains DROP_LINKS (RDO1) without NAVMESH (RNM1)",
                ));
            };
            drops.validate_against_rnm1_crc(nm, nm_crc, navmesh_detail_opt.as_ref())?;
        }

        Ok(Self {
            header: verified.header,
            sections: verified.sections,
            bvh,
            navmesh: navmesh_opt,
            navmesh_detail: navmesh_detail_opt,
            drop_links: drop_links_opt,
            water_volumes: water_parsed_opt,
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

    /// Returns `true` when optional `RDM1` (`SECTION_KIND_NAVMESH_DETAIL = 0x0006`) is loaded.
    #[inline]
    pub fn has_detail_mesh(&self) -> bool {
        self.navmesh_detail.is_some()
    }

    /// Returns the optional `RDM1` detail heightmesh paired with `NAVMESH`.
    #[inline]
    pub fn detail_mesh(&self) -> Option<&NavMeshDetail> {
        self.navmesh_detail.as_ref()
    }

    /// Returns `true` when optional `RDO1` (`SECTION_KIND_DROP_LINKS = 0x0007`) is loaded.
    #[inline]
    pub fn has_drop_links(&self) -> bool {
        self.drop_links.is_some()
    }

    /// Returns the optional `RDO1` directed one-way drop-links paired with `NAVMESH`.
    #[inline]
    pub fn drop_links(&self) -> Option<&DropLinksData> {
        self.drop_links.as_ref()
    }

    /// Evaluates exact detail-mesh Z at `(x, y)` for `poly_id`, falling back to
    /// `NavMeshData::poly_z_at_xy` when `RDM1` is absent or the poly is flat-omitted.
    /// Returns `None` if `NAVMESH` is absent or `poly_id` is out of range.
    #[inline]
    pub fn poly_detail_z_at_xy(&self, poly_id: u32, x: f32, y: f32) -> Option<f32> {
        let nm = self.navmesh.as_ref()?;
        if poly_id as usize >= nm.poly_count() {
            return None;
        }
        Some(nm.poly_surface_z_at_xy(poly_id, x, y, self.navmesh_detail.as_ref()))
    }

    /// Finds the polygon containing `(pos_raw[0], pos_raw[1])` whose surface Z (from `RDM1`
    /// when loaded, else coarse `poly_z_at_xy`) is closest to `pos_raw[2]` within `z_tol`.
    #[inline]
    pub fn find_poly_containing_xy_near_z_raw(
        &self,
        pos_raw: [f32; 3],
        z_tol: f32,
    ) -> Option<u32> {
        self.navmesh.as_ref()?.find_poly_containing_xy_near_z_with_detail(
            pos_raw,
            z_tol,
            self.navmesh_detail.as_ref(),
        )
    }

    #[inline]
    pub fn water_volumes(&self) -> Option<&WaterVolumesData> {
        self.water_volumes.as_ref()
    }

    #[inline]
    pub fn water_volumes_raw(&self) -> Option<&[u8]> {
        self.water_volumes_raw.as_deref()
    }

    /// Queries optional `RWV1` water volume at raw UE2 point `(x, y, z_raw)`,
    /// returning `Some((bottom_raw, surface_raw))` when submerged.
    #[inline]
    pub fn water_volume_at(&self, x: f32, y: f32, z_raw: f32) -> Option<(f32, f32)> {
        self.water_volumes.as_ref()?.water_volume_at(x, y, z_raw)
    }

    /// Queries optional `RWV1` water volume in server standing coordinates
    /// (`server_z = raw_z + SERVER_Z_OFFSET`), returning `Some((bottom_server, surface_server))`.
    #[inline]
    pub fn water_volume_at_server(&self, x: f32, y: f32, z_server: f32) -> Option<(f32, f32)> {
        let (bottom_raw, surface_raw) = self.water_volume_at(x, y, server_to_raw_z(z_server))?;
        Some((raw_to_server_z(bottom_raw), raw_to_server_z(surface_raw)))
    }

    /// Returns `true` when optional `RWV1` water volumes are loaded and advertise
    /// `WATER_FLAG_HAS_KIND`.
    #[inline]
    pub fn water_volumes_has_kind(&self) -> bool {
        self.water_volumes
            .as_ref()
            .is_some_and(WaterVolumesData::has_kind)
    }

    /// Returns the [`WaterKind`] of the winning water volume strictly containing raw UE2 point
    /// `(x, y, z_raw)`, or `Some(WaterKind::Unknown)` on legacy `flags=0` packs.
    #[inline]
    pub fn water_kind_at(&self, x: f32, y: f32, z_raw: f32) -> Option<WaterKind> {
        self.water_volumes
            .as_ref()?
            .water_volume_kind_at(x, y, z_raw)
    }

    /// Returns the [`WaterKind`] of the winning water volume strictly containing server standing
    /// point `(x, y, z_server)`.
    #[inline]
    pub fn water_kind_at_server(&self, x: f32, y: f32, z_server: f32) -> Option<WaterKind> {
        self.water_kind_at(x, y, server_to_raw_z(z_server))
    }

    /// Returns `true` when `NAVMESH` is present and advertises `RNM1_FLAG_HAS_SOURCE_KIND`.
    #[inline]
    pub fn has_source_kind(&self) -> bool {
        self.navmesh
            .as_ref()
            .is_some_and(NavMeshData::has_source_kind)
    }

    /// Returns the 3-bit [`PolySourceKind`] for `poly_id` when `NAVMESH` is present and in range.
    #[inline]
    pub fn poly_source_kind(&self, poly_id: u32) -> Option<PolySourceKind> {
        self.navmesh.as_ref()?.poly_source_kind(poly_id)
    }

    /// Returns `true` when `NAVMESH` is present and advertises `RNM1_FLAG_HAS_SKY_OCCLUDED`.
    ///
    /// Sky occlusion is an honest upward-ray/column check (NOT semantic `Indoor`, which requires
    /// `ZoneInfo`).
    #[inline]
    pub fn has_sky_occluded(&self) -> bool {
        self.navmesh
            .as_ref()
            .is_some_and(NavMeshData::has_sky_occluded)
    }

    /// Returns whether `poly_id` is sky-occluded when `NAVMESH` is present, advertises
    /// `RNM1_FLAG_HAS_SKY_OCCLUDED`, and `poly_id` is in bounds.
    ///
    /// Sky occlusion is an honest upward-ray/column check (NOT semantic `Indoor`, which requires
    /// `ZoneInfo`).
    #[inline]
    pub fn poly_sky_occluded(&self, poly_id: u32) -> Option<bool> {
        self.navmesh.as_ref()?.poly_sky_occluded(poly_id)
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
            + self
                .navmesh_detail
                .as_ref()
                .map_or(0, NavMeshDetail::ram_bytes)
            + self
                .drop_links
                .as_ref()
                .map_or(0, DropLinksData::ram_bytes)
            + self
                .water_volumes
                .as_ref()
                .map_or(0, WaterVolumesData::ram_bytes)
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

    /// Surface-Z tolerance for matching a BVH hit against `pid`.
    /// Uses tight `terrain_interior_err_u` for `Terrain` polys so unrelated stair/edge
    /// outliers never widen terrain matching or pinhole guards. Non-terrain polys cap at
    /// `NAVMESH_SURFACE_Z_TOL_UE2` (`20.0`) so bridge/dock pinholes remain caught.
    #[inline]
    fn poly_surface_z_tol(&self, nm: &NavMeshData, pid: u32) -> f32 {
        match &self.navmesh_detail {
            Some(detail) => {
                let quant = self.bvh.max_quant_error_ue2.max(0.0);
                match nm.poly_source_kind(pid) {
                    Some(PolySourceKind::Terrain) => {
                        detail.terrain_interior_err_u() + quant + 1.0
                    }
                    _ => (detail
                        .other_max_err_u()
                        .max(detail.terrain_interior_err_u())
                        + quant
                        + 1.0)
                        .min(NAVMESH_SURFACE_Z_TOL_UE2),
                }
            }
            None => NAVMESH_SURFACE_Z_TOL_UE2,
        }
    }

    /// Returns `true` when no BVH geometry lies strictly between `upper_z - 1.0` and `lower_z - 11.0`.
    #[inline]
    fn is_sole_upward_bvh_surface(&self, x: f32, y: f32, upper_z: f32, lower_z: f32) -> bool {
        self.bvh
            .raycast(
                [x, y, upper_z - 1.0],
                [0.0, 0.0, -1.0],
                0.0,
                (upper_z - lower_z + 10.0).max(0.0),
            )
            .is_none()
    }

    /// Guarded fallback matching a sole upward-facing BVH hit to a bowed
    /// `PolySourceKind::Terrain` / `SurfaceTag::Walkable` NavMesh quad sitting below it.
    /// Used only when `RDM1` detail heights are absent. Rejects steep cliffs, legacy
    /// untagged NavMeshes, non-terrain sources, and upper decks/bridges above any lower
    /// BVH surface.
    fn find_bowed_terrain_poly_for_hit(&self, hit: RayHit) -> Option<(u32, SurfaceTag)> {
        if self.navmesh_detail.is_some() || hit.normal[2] < BOWED_TERRAIN_MIN_NORMAL_Z {
            return None;
        }
        let nm = self.navmesh.as_ref()?;
        if !nm.has_source_kind() || nm.poly_meta.is_empty() {
            return None;
        }
        let (ox, oy) = nm.region_origin();
        let grid_side = nm.spatial_grid_side as i32;
        let cell_world = REGION_WORLD_SIZE as f32 / grid_side as f32;
        let gx = ((hit.point[0] - ox) / cell_world).floor() as i32;
        let gy = ((hit.point[1] - oy) / cell_world).floor() as i32;
        if gx < 0 || gx >= grid_side || gy < 0 || gy >= grid_side {
            return None;
        }
        let cell = (gx as usize) * (grid_side as usize) + (gy as usize);
        let a = nm.spatial_offsets[cell] as usize;
        let b = nm.spatial_offsets[cell + 1] as usize;
        let mut closest_below: Option<(u32, f32, f32)> = None;
        for &pid in &nm.spatial_polys[a..b] {
            if !nm.point_in_poly_xy(pid, hit.point[0], hit.point[1]) {
                continue;
            }
            let nm_z = nm.poly_z_at_xy(pid, hit.point[0], hit.point[1]);
            let gap = hit.point[2] - nm_z;
            if gap > NAVMESH_SURFACE_Z_TOL_UE2
                && gap <= BOWED_TERRAIN_MAX_GAP_UE2
                && closest_below.is_none_or(|(_, _, bg)| gap < bg)
            {
                closest_below = Some((pid, nm_z, gap));
            }
        }
        let (pid, nm_z, _) = closest_below?;
        if nm.poly_source_kind(pid) != Some(PolySourceKind::Terrain) {
            return None;
        }
        let tag = SurfaceTag::from_u8(nm.poly_meta[pid as usize].surface_tag).ok()?;
        if tag != SurfaceTag::Walkable {
            return None;
        }
        if !self.is_sole_upward_bvh_surface(hit.point[0], hit.point[1], hit.point[2], nm_z) {
            return None;
        }
        Some((pid, tag))
    }

    /// Matches a BVH surface hit using `RDM1` detail Z + per-poly tolerance when loaded
    /// (strict, no bowed-terrain widening), or `NAVMESH_SURFACE_Z_TOL_UE2` falling back
    /// only to sole-upward bowed `Terrain`/`Walkable` polygons when `RDM1` is absent.
    fn match_hit_poly(&self, hit: RayHit) -> Option<(u32, SurfaceTag)> {
        let nm = self.navmesh.as_ref()?;
        let detail = self.navmesh_detail.as_ref();
        if let Some(pid) = nm.find_poly_containing_xy_near_z_with_detail_tol(
            hit.point,
            detail,
            |pid| self.poly_surface_z_tol(nm, pid),
        ) && let Ok(tag) = SurfaceTag::from_u8(nm.poly_meta[pid as usize].surface_tag)
        {
            return Some((pid, tag));
        }
        if detail.is_some() {
            return None;
        }
        self.find_bowed_terrain_poly_for_hit(hit)
    }

    /// Start-step (`i == 0`) bowed-terrain resolver for `walk_straight_end_raw` when
    /// `RDM1` is absent. Accepts a `Terrain`/`Walkable` polygon beneath `from_raw` only
    /// when `resolve_navmesh_bvh_floor_raw` maps back to the sole upward-facing BVH floor
    /// within `max_step_dz` of `from_raw[2]`.
    fn find_bowed_terrain_start_poly_raw(
        &self,
        from_raw: [f32; 3],
        max_step_dz: f32,
    ) -> Option<u32> {
        if self.navmesh_detail.is_some() {
            return None;
        }
        let nm = self.navmesh.as_ref()?;
        let hit = self.bvh.raycast(
            [from_raw[0], from_raw[1], from_raw[2] + 2.0],
            [0.0, 0.0, -1.0],
            0.0,
            max_step_dz + 2.0,
        )?;
        if (hit.point[2] - from_raw[2]).abs() > max_step_dz {
            return None;
        }
        let (pid, tag) = self.find_bowed_terrain_poly_for_hit(hit)?;
        if tag != SurfaceTag::Walkable {
            return None;
        }
        let nm_z = nm.poly_z_at_xy(pid, from_raw[0], from_raw[1]);
        let resolved_z = self.resolve_navmesh_bvh_floor_raw(
            [from_raw[0], from_raw[1], nm_z],
            BOWED_TERRAIN_MAX_GAP_UE2,
        );
        if (resolved_z - hit.point[2]).abs() > 1.0 || (resolved_z - from_raw[2]).abs() > max_step_dz {
            return None;
        }
        Some(pid)
    }

    /// Classifies a BVH hit point using `NAVMESH` (and `RDM1` detail Z when present)
    /// or a non-walkable fallback.
    fn classify_hit_point(&self, hit: RayHit) -> SurfaceTag {
        if let Some((_pid, tag)) = self.match_hit_poly(hit) {
            return tag;
        }
        // Any hit not matched to a NavMesh polygon is non-navigable. Do not falsely
        // label arbitrary steep geometry (walls, cliffs, trunks, fences) as Roof.
        SurfaceTag::DetachedFlat
    }

    /// Snaps a `NavMesh` sample Z onto the local upward-facing BVH floor with underside guard.
    /// Uses tight `±12u` when `RDM1` detail heights are loaded (preventing upper-platform snaps
    /// while still tolerating `StaticMesh`/`Mixed` `+4..+12u` offsets) and `±28u` when `RDM1`
    /// is absent (handling bowed coarse terrain/ramps).
    fn snap_local_bvh_floor_checked(&self, pos_raw: [f32; 3]) -> (f32, bool) {
        let half: f32 = if self.navmesh_detail.is_some() {
            12.0
        } else {
            28.0
        };
        if let Some(hit) = self.bvh.raycast(
            [pos_raw[0], pos_raw[1], pos_raw[2] + half],
            [0.0, 0.0, -1.0],
            0.0,
            half * 2.0,
        ) {
            if hit.normal[2] <= 0.5 {
                return (pos_raw[2], true);
            }
            if hit.point[2] > pos_raw[2] + 0.5 {
                let check_len = (hit.point[2] - pos_raw[2] - 1.0).max(0.0);
                if check_len > 0.0
                    && let Some(sub) = self.bvh.raycast(
                        [pos_raw[0], pos_raw[1], pos_raw[2] + 0.5],
                        [0.0, 0.0, 1.0],
                        0.0,
                        check_len,
                    )
                    && sub.normal[2] < -0.5
                {
                    return (pos_raw[2], true);
                }
            }
            return (hit.point[2], true);
        }
        (pos_raw[2], false)
    }

    /// Resolves the local BVH floor Z for a `NavMesh` point.
    /// When `RDM1` is loaded, stays strictly within `±12u` (no blind upward cast).
    /// When `RDM1` is absent, keeps `snap_to_local_bvh_floor_raw` within `±28u` while
    /// handling terrain/ramp polygons whose simplified convex plane bows `> 28u`
    /// (up to `max_up`) beneath the sole upward-facing BVH surface.
    fn resolve_navmesh_bvh_floor_raw(&self, pt_raw: [f32; 3], max_up: f32) -> f32 {
        let (base_z, hit_within_half) = self.snap_local_bvh_floor_checked(pt_raw);
        if hit_within_half || self.navmesh_detail.is_some() || max_up <= 0.0 {
            return base_z;
        }
        if let Some(hit) = self.bvh.raycast(
            [pt_raw[0], pt_raw[1], pt_raw[2] + 0.5],
            [0.0, 0.0, 1.0],
            0.0,
            max_up + 1.5,
        ) && hit.normal[2] > 0.5
            && self.is_sole_upward_bvh_surface(pt_raw[0], pt_raw[1], hit.point[2], pt_raw[2])
        {
            return hit.point[2];
        }
        base_z
    }

    /// Snaps a `NavMesh` sample Z onto the nearby upward-facing BVH floor surface
    /// (`±12u` when `RDM1` detail heights are loaded, `±28u` when `RDM1` is absent)
    /// so upward headroom rays do not self-intersect a slightly higher triangle beneath
    /// the player's feet.
    ///
    /// Rejects upward snaps above a downward-facing underside (`normal.z < -0.5`) so
    /// closed low lintels, tables, or ceilings cannot be mistaken for the local floor.
    pub fn snap_to_local_bvh_floor_raw(&self, pos_raw: [f32; 3]) -> f32 {
        self.snap_local_bvh_floor_checked(pos_raw).0
    }

    /// Returns `true` when `pt_raw` (sampled from `NavMesh`) has at least
    /// `min_clearance` vertical headroom above the local BVH floor surface.
    #[inline]
    pub fn has_headroom_at_navmesh_point_raw(&self, pt_raw: [f32; 3], min_clearance: f32) -> bool {
        if min_clearance <= 0.0 {
            return true;
        }
        let base_z = self.resolve_navmesh_bvh_floor_raw(pt_raw, min_clearance);
        !self.has_ceiling_within_raw([pt_raw[0], pt_raw[1], base_z], min_clearance)
    }

    /// Casts straight down from `[x, y, start_z]` up to `max_drop`, skipping
    /// non-upward hits (`!(normal[2] > 0.0)`) such as pier undersides or vertical walls.
    /// Keeps the ray origin fixed and advances `t_min` by a small bounded epsilon so
    /// previously skipped triangles compute bit-identical `t` and cannot re-hit.
    fn raycast_upward_floor_raw(
        &self,
        x: f32,
        y: f32,
        start_z: f32,
        max_drop: f32,
    ) -> Option<RayHit> {
        if !x.is_finite()
            || !y.is_finite()
            || !start_z.is_finite()
            || !max_drop.is_finite()
            || max_drop <= 0.0
        {
            return None;
        }
        let origin = [x, y, start_z];
        let mut t_min = 0.0f32;
        for _ in 0..FLOOR_RAY_MAX_SKIP_HITS {
            if t_min > max_drop {
                return None;
            }
            let hit = self.bvh.raycast(origin, [0.0, 0.0, -1.0], t_min, max_drop)?;
            if !hit.t.is_finite() || !hit.point[2].is_finite() {
                return None;
            }
            if hit.normal[2].is_finite() && hit.normal[2] > 0.0 {
                return Some(hit);
            }
            let eps = (1e-3_f32).max(hit.t.abs() * 1e-6);
            let next_t = hit.t + eps;
            if !next_t.is_finite() || next_t <= t_min {
                return None;
            }
            t_min = next_t;
        }
        None
    }

    /// Finds floor Z and [`SurfaceTag`] at `(x, y)` probing downward from `hint_raw_z + max_probe_up`.
    ///
    /// Skips non-upward BVH hits (`normal[2] <= 0.0` or non-finite, e.g. under-pier
    /// undersides and vertical walls) in a bounded loop so the probe resolves the actual
    /// upward-facing floor beneath them while keeping `bvh.raycast` two-sided for LOS.
    ///
    /// Falls back to a containing walkable `NavMesh` polygon near `hint_raw_z` when:
    /// - the first upward BVH hit is a non-walkable overhead surface (`Roof` / `DetachedFlat`)
    ///   well above `hint_raw_z` (`> +12u`), preventing low lintels from masking the floor, or
    /// - the point vertical BVH ray slips through a narrow seam (e.g. bridge deck edge)
    ///   and strikes terrain far below (`< nm_z - tol`, where `tol` is per-poly: tight
    ///   `terrain_interior_err_u + bvh.max_quant_error_ue2 + 1.0` for `Terrain`, non-terrain
    ///   capped at `20.0`, or legacy `20.0` when `RDM1` is absent).
    pub fn floor_z_raw(
        &self,
        x: f32,
        y: f32,
        hint_raw_z: f32,
        max_probe_up: f32,
    ) -> Option<(f32, SurfaceTag)> {
        if !x.is_finite() || !y.is_finite() || !hint_raw_z.is_finite() || !max_probe_up.is_finite()
        {
            return None;
        }
        let probe_up = max_probe_up.max(0.0);
        let top_z = hint_raw_z + probe_up;
        if !top_z.is_finite() {
            return None;
        }
        let max_drop = (top_z - self.bvh.origin_min[2] + 32.0).max(2000.0);
        let detail = self.navmesh_detail.as_ref();
        if let Some(hit) = self.raycast_upward_floor_raw(x, y, top_z, max_drop) {
            let tag = self.classify_hit_point(hit);
            if let Some(nm) = &self.navmesh
                && let Some(pid) = nm.find_poly_containing_xy_near_z_with_detail(
                    [x, y, hint_raw_z],
                    probe_up.max(32.0),
                    detail,
                )
                && let Ok(nm_tag) = SurfaceTag::from_u8(nm.poly_meta[pid as usize].surface_tag)
                && nm_tag.is_walkable()
            {
                let nm_z = nm.poly_surface_z_at_xy(pid, x, y, detail);
                let surface_tol = self.poly_surface_z_tol(nm, pid);
                if !tag.is_walkable()
                    && hit.point[2] > hint_raw_z + 12.0
                    && (nm_z - hint_raw_z).abs() < (hit.point[2] - hint_raw_z).abs()
                {
                    let sub_top = (nm_z + 12.0).min(hit.point[2] - 0.5);
                    if sub_top > self.bvh.origin_min[2]
                        && let Some(sub_hit) = self.raycast_upward_floor_raw(
                            x,
                            y,
                            sub_top,
                            (sub_top - self.bvh.origin_min[2] + 32.0).max(128.0),
                        )
                        && (sub_hit.point[2] - nm_z).abs() <= surface_tol
                    {
                        return Some((sub_hit.point[2], nm_tag));
                    }
                    return Some((nm_z, nm_tag));
                }
                if hit.point[2] < nm_z - surface_tol {
                    return Some((nm_z, nm_tag));
                }
            }
            return Some((hit.point[2], tag));
        }
        let nm = self.navmesh.as_ref()?;
        let pid = nm.find_poly_containing_xy_near_z_with_detail(
            [x, y, hint_raw_z],
            probe_up.max(64.0),
            detail,
        )?;
        let tag = SurfaceTag::from_u8(nm.poly_meta[pid as usize].surface_tag).ok()?;
        let z = nm.poly_surface_z_at_xy(pid, x, y, detail);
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
        let detail = self.navmesh_detail.as_ref();
        let max_drop = (pos_raw[2] + 2.0 - self.bvh.origin_min[2] + 32.0).max(2000.0);
        if let Some(hit) = self
            .bvh
            .raycast([pos_raw[0], pos_raw[1], pos_raw[2] + 2.0], [0.0, 0.0, -1.0], 0.0, max_drop)
        {
            // Direct landing is allowed only when matched strictly to a safe NavMesh polygon
            // (never Roof, DetachedFlat, WaterBed, or isolated roof-edge islands on full regions)
            // with adequate headroom.
            if let Some(nm) = &self.navmesh
                && let Some((pid, tag)) = self.match_hit_poly(hit)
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
            for (pid, pt, tag, _score) in
                nm.collect_polys_in_radius_with_detail(pos_raw, search_radius, detail)
            {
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
        let detail = self.navmesh_detail.as_ref();
        let mut res = if min_clearance <= f32::from(nm.min_clearance) {
            nm.find_path_with_filters_and_detail(
                from_raw,
                to_raw,
                max_nodes,
                detail,
                |_| true,
                allow_edge,
            )?
        } else {
            // Caller requested taller clearance than baked into RNM1; verify via live BVH ceiling rays.
            if self.has_ceiling_within_raw(from_raw, min_clearance)
                || self.has_ceiling_within_raw(to_raw, min_clearance)
            {
                return None;
            }
            nm.find_path_with_filters_and_detail(
                from_raw,
                to_raw,
                max_nodes,
                detail,
                |pid| {
                    let c = nm.poly_centroid(pid);
                    let cz = nm.poly_surface_z_at_xy(pid, c[0], c[1], detail);
                    !self.has_ceiling_within_raw([c[0], c[1], cz], min_clearance)
                },
                allow_edge,
            )?
        };
        if let Some(d) = detail {
            res.waypoints = d.drape_polyline_z(nm, &res.waypoints, DETAIL_DEFAULT_DRAPE_EPS_U);
            let mut draped_len = 0.0f32;
            for w in res.waypoints.windows(2) {
                draped_len += dist3(w[0], w[1]);
            }
            res.smoothed_len = draped_len;
        }
        Some(res)
    }

    /// Runs zero-allocation (steady-state) A* + SSFA funnel pathfinding in `RawUe2`
    /// coordinates using reusable `scratch` buffers and a directed-edge predicate.
    ///
    /// When `RDM1` detail heights are loaded, uses them for start/goal polygon lookup
    /// and elevated-clearance ceiling checks, while omitting allocating polyline draping
    /// to preserve zero steady-state allocations (callers needing draped waypoints can
    /// use [`Self::find_path_with_edge_filter_raw`] or [`NavMeshDetail::drape_polyline_z`]).
    pub fn find_path_with_scratch_raw<F>(
        &self,
        from_raw: [f32; 3],
        to_raw: [f32; 3],
        min_clearance: f32,
        max_nodes: usize,
        scratch: &mut QueryScratch,
        allow_edge: F,
    ) -> Option<NavPathSummary>
    where
        F: FnMut([f32; 3], [f32; 3]) -> bool,
    {
        let nm = self.navmesh.as_ref()?;
        let detail = self.navmesh_detail.as_ref();
        if min_clearance <= f32::from(nm.min_clearance) {
            return nm.find_path_with_scratch_and_detail(
                from_raw,
                to_raw,
                max_nodes,
                detail,
                scratch,
                |_| true,
                allow_edge,
            );
        }
        if self.has_ceiling_within_raw(from_raw, min_clearance)
            || self.has_ceiling_within_raw(to_raw, min_clearance)
        {
            return None;
        }
        nm.find_path_with_scratch_and_detail(
            from_raw,
            to_raw,
            max_nodes,
            detail,
            scratch,
            |pid| {
                let c = nm.poly_centroid(pid);
                let cz = nm.poly_surface_z_at_xy(pid, c[0], c[1], detail);
                !self.has_ceiling_within_raw([c[0], c[1], cz], min_clearance)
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
    ///
    /// When `RDM1` detail heights are loaded, tracks exact detail Z with zero per-step floor
    /// BVH rays and performs `~128u` ground-following LOS segment checks (splitting automatically
    /// at hill crests/valleys). Without `RDM1`, tracks local BVH floor heights per step with
    /// horizontal wall-LOS segment checks and guarded `i == 0` bowed-terrain start recovery.
    #[inline]
    pub fn walk_straight_end_raw(
        &self,
        from_raw: [f32; 3],
        to_raw: [f32; 3],
        min_clearance: f32,
    ) -> (bool, [f32; 3]) {
        let (reached, end, _) =
            self.walk_straight_end_with_stop_poly_raw(from_raw, to_raw, min_clearance);
        (reached, end)
    }

    /// Traces a straight-line walk in `RawUe2` coordinates, returning
    /// `(reached, stop_point_raw, last_poly_id)` where `last_poly_id` is the last walkable
    /// `RNM1` polygon occupied before stopping (or reaching `to_raw`).
    pub fn walk_straight_end_with_stop_poly_raw(
        &self,
        from_raw: [f32; 3],
        to_raw: [f32; 3],
        min_clearance: f32,
    ) -> (bool, [f32; 3], Option<u32>) {
        let Some(nm) = &self.navmesh else {
            return (false, from_raw, None);
        };
        let detail = self.navmesh_detail.as_ref();
        let dx = to_raw[0] - from_raw[0];
        let dy = to_raw[1] - from_raw[1];
        let horiz = dx.hypot(dy);
        let step = f32::from(nm.cs).max(8.0);
        let steps = (horiz / step).ceil().max(1.0) as usize;
        let max_step_dz = f32::from(nm.max_climb).max(20.0) + step;
        let probe_h = (min_clearance * 0.5).clamp(4.0, 24.0);

        if detail.is_some() {
            let check_los_seg = |start: [f32; 3], end: [f32; 3]| -> Option<([f32; 3], Option<u32>)> {
                let a = [start[0], start[1], start[2] + probe_h];
                let b = [end[0], end[1], end[2] + probe_h];
                let hit = self.bvh.raycast_segment(a, b)?;
                let sdx = end[0] - start[0];
                let sdy = end[1] - start[1];
                let sdz = end[2] - start[2];
                let seg_len = (sdx * sdx + sdy * sdy + sdz * sdz).sqrt();
                let safe_t = if seg_len > 1e-4 {
                    ((hit.t - step.min(hit.t)).max(0.0) / seg_len).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let stop_x = start[0] + sdx * safe_t;
                let stop_y = start[1] + sdy * safe_t;
                let hint_z = start[2] + sdz * safe_t;
                let stop_pid = nm.find_poly_containing_xy_near_z_with_detail(
                    [stop_x, stop_y, hint_z],
                    max_step_dz,
                    detail,
                );
                let stop_z = stop_pid
                    .map_or(start[2], |pid| nm.poly_surface_z_at_xy(pid, stop_x, stop_y, detail));
                Some(([stop_x, stop_y, stop_z], stop_pid))
            };

            let mut prev_z = from_raw[2];
            let mut prev_dz = 0.0f32;
            let mut last_ok = from_raw;
            let mut last_pid: Option<u32> = None;
            let mut los_anchor = from_raw;
            const DETAIL_LOS_SEG_LEN: f32 = 128.0;

            let fail_stop =
                |anchor: [f32; 3], ok: [f32; 3], ok_pid: Option<u32>| -> (bool, [f32; 3], Option<u32>) {
                    if ok != anchor
                        && let Some((stop, stop_pid)) = check_los_seg(anchor, ok)
                    {
                        return (false, stop, stop_pid.or(ok_pid));
                    }
                    (false, ok, ok_pid)
                };

            for i in 0..=steps {
                let t = i as f32 / steps as f32;
                let px = from_raw[0] + dx * t;
                let py = from_raw[1] + dy * t;
                let hint_z = from_raw[2] + (to_raw[2] - from_raw[2]) * t;
                let Some(pid) = nm
                    .find_poly_containing_xy_near_z_with_detail(
                        [px, py, prev_z],
                        max_step_dz,
                        detail,
                    )
                    .or_else(|| {
                        nm.find_poly_containing_xy_near_z_with_detail(
                            [px, py, hint_z],
                            max_step_dz,
                            detail,
                        )
                    })
                else {
                    return fail_stop(los_anchor, last_ok, last_pid);
                };
                let Ok(tag) = SurfaceTag::from_u8(nm.poly_meta[pid as usize].surface_tag) else {
                    return fail_stop(los_anchor, last_ok, last_pid);
                };
                if !tag.is_walkable() {
                    return fail_stop(los_anchor, last_ok, last_pid);
                }
                let z = nm.poly_surface_z_at_xy(pid, px, py, detail);
                if i > 0 && (z - prev_z).abs() > max_step_dz {
                    return fail_stop(los_anchor, last_ok, last_pid);
                }
                if min_clearance > 0.0
                    && (min_clearance > f32::from(nm.min_clearance) || i == 0 || i == steps)
                    && !self.has_headroom_at_navmesh_point_raw([px, py, z], min_clearance)
                {
                    return fail_stop(los_anchor, last_ok, last_pid);
                }

                let cur_pt = [px, py, z];
                if i == 0 {
                    los_anchor = cur_pt;
                } else {
                    let cur_dz = z - prev_z;
                    // Flush segment at slope reversal (hill crest/valley trough) before advancing.
                    if cur_dz * prev_dz < 0.0 && last_ok != los_anchor {
                        if let Some((stop, stop_pid)) = check_los_seg(los_anchor, last_ok) {
                            return (false, stop, stop_pid.or(last_pid));
                        }
                        los_anchor = last_ok;
                    }
                    let anchor_dist = (px - los_anchor[0]).hypot(py - los_anchor[1]);
                    if anchor_dist >= DETAIL_LOS_SEG_LEN || i == steps {
                        if let Some((stop, stop_pid)) = check_los_seg(los_anchor, cur_pt) {
                            return (false, stop, stop_pid.or(last_pid));
                        }
                        los_anchor = cur_pt;
                    }
                    if cur_dz.abs() > 1e-3 {
                        prev_dz = cur_dz;
                    }
                }

                prev_z = z;
                last_ok = cur_pt;
                last_pid = Some(pid);
            }
            return (true, last_ok, last_pid);
        }

        // Legacy / non-RDM1 path: ground-following per-step BVH floor + wall-LOS checks
        // with guarded i == 0 bowed-terrain start recovery.
        let floor_probe_up = min_clearance.max(f32::from(nm.min_clearance)).max(64.0);
        let mut prev_z = from_raw[2];
        let mut prev_px = from_raw[0];
        let mut prev_py = from_raw[1];
        let mut prev_floor_z = from_raw[2];
        let mut last_ok = from_raw;
        let mut last_pid: Option<u32> = None;
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            let px = from_raw[0] + dx * t;
            let py = from_raw[1] + dy * t;
            let hint_z = from_raw[2] + (to_raw[2] - from_raw[2]) * t;
            let mut used_bowed_start_fallback = false;
            let Some(pid) = nm
                .find_poly_containing_xy_near_z([px, py, prev_z], max_step_dz)
                .or_else(|| nm.find_poly_containing_xy_near_z([px, py, hint_z], max_step_dz))
                .or_else(|| {
                    if i == 0 {
                        let pid = self.find_bowed_terrain_start_poly_raw(
                            [px, py, from_raw[2]],
                            max_step_dz,
                        )?;
                        used_bowed_start_fallback = true;
                        Some(pid)
                    } else {
                        None
                    }
                })
            else {
                return (false, last_ok, last_pid);
            };
            let Ok(tag) = SurfaceTag::from_u8(nm.poly_meta[pid as usize].surface_tag) else {
                return (false, last_ok, last_pid);
            };
            if !tag.is_walkable() {
                return (false, last_ok, last_pid);
            }
            let z = nm.poly_z_at_xy(pid, px, py);
            if i > 0 && (z - prev_z).abs() > max_step_dz {
                return (false, last_ok, last_pid);
            }
            let cur_floor_z = self.resolve_navmesh_bvh_floor_raw([px, py, z], floor_probe_up);
            if min_clearance > 0.0
                && (min_clearance > f32::from(nm.min_clearance) || i == 0 || i == steps)
                && self.has_ceiling_within_raw([px, py, cur_floor_z], min_clearance)
            {
                return (false, last_ok, last_pid);
            }
            if i > 0 {
                let a = [prev_px, prev_py, prev_floor_z + probe_h];
                let b = [px, py, cur_floor_z + probe_h];
                if self.bvh.raycast_segment(a, b).is_some() {
                    return (false, last_ok, last_pid);
                }
            }
            prev_z = z;
            prev_px = px;
            prev_py = py;
            prev_floor_z = cur_floor_z;
            if !used_bowed_start_fallback {
                last_ok = [px, py, z];
                last_pid = Some(pid);
            }
        }
        (true, last_ok, last_pid)
    }

    /// Bounded 3-tier off-mesh recovery in `RawUe2` coordinates (`0` heap allocations on T0/T1;
    /// T2 additionally checks `is_in_safe_component` on full-sized regions).
    ///
    /// Every candidate must be walkable, have adequate headroom, pass horizontal BVH wall-LOS
    /// from `pos_raw`, and pass caller-supplied `allow_transition(from_raw, to_raw)` so recovery
    /// never blinks through static walls or closed dynamic doors/barriers.
    pub fn recover_off_mesh_raw<F>(
        &self,
        pos_raw: [f32; 3],
        min_clearance: f32,
        mut allow_transition: F,
    ) -> Option<OffMeshRecovery>
    where
        F: FnMut([f32; 3], [f32; 3]) -> bool,
    {
        let nm = self.navmesh.as_ref()?;
        let detail = self.navmesh_detail.as_ref();
        let enforce_component = nm.poly_count() >= MIN_RELOCATE_COMPONENT_POLYS;
        let probe_h = if min_clearance > 0.0 {
            (min_clearance * 0.5).clamp(4.0, 24.0)
        } else {
            4.0
        };
        let max_bow_up = min_clearance.max(BOWED_TERRAIN_MAX_GAP_UE2);
        let from_floor_z = self.resolve_navmesh_bvh_floor_raw(pos_raw, max_bow_up);
        let los_from = [pos_raw[0], pos_raw[1], from_floor_z + probe_h];

        for (tier_idx, &(half_xy, half_z)) in OFF_MESH_RECOVERY_TIERS.iter().enumerate() {
            let require_safe_comp = tier_idx == 2 && enforce_component;
            let hit = nm.find_nearest_poly_bounded_with_detail_and_filter(
                pos_raw,
                half_xy,
                half_z,
                detail,
                |pid, pt, tag| {
                    if !tag.is_walkable() {
                        return false;
                    }
                    if require_safe_comp
                        && !nm.is_in_safe_component(pid, MIN_RELOCATE_COMPONENT_POLYS)
                    {
                        return false;
                    }
                    let to_floor_z = self.resolve_navmesh_bvh_floor_raw(pt, max_bow_up);
                    if min_clearance > 0.0
                        && self.has_ceiling_within_raw([pt[0], pt[1], to_floor_z], min_clearance)
                    {
                        return false;
                    }
                    let los_to = [pt[0], pt[1], to_floor_z + probe_h];
                    if self.bvh.raycast_segment(los_from, los_to).is_some() {
                        return false;
                    }
                    allow_transition(pos_raw, [pt[0], pt[1], to_floor_z])
                },
            );
            if let Some((poly_id, pt)) = hit {
                let to_floor_z = self.resolve_navmesh_bvh_floor_raw(pt, max_bow_up);
                let tag = SurfaceTag::from_u8(nm.poly_meta[poly_id as usize].surface_tag).ok()?;
                return Some(OffMeshRecovery {
                    poly_id,
                    pos: [pt[0], pt[1], to_floor_z],
                    tag,
                    tier: tier_idx as u8,
                });
            }
        }
        None
    }

    /// Server-frame wrapper (`server_z = raw_z + SERVER_Z_OFFSET`) for
    /// [`Self::recover_off_mesh_raw`]. `allow_transition` is evaluated in server coordinates.
    #[inline]
    pub fn recover_off_mesh_server<F>(
        &self,
        pos_server: [f32; 3],
        min_clearance: f32,
        mut allow_transition: F,
    ) -> Option<OffMeshRecovery>
    where
        F: FnMut([f32; 3], [f32; 3]) -> bool,
    {
        let mut rec = self.recover_off_mesh_raw(
            [pos_server[0], pos_server[1], server_to_raw_z(pos_server[2])],
            min_clearance,
            |from_raw, to_raw| {
                allow_transition(
                    [from_raw[0], from_raw[1], raw_to_server_z(from_raw[2])],
                    [to_raw[0], to_raw[1], raw_to_server_z(to_raw[2])],
                )
            },
        )?;
        rec.pos[2] = raw_to_server_z(rec.pos[2]);
        Some(rec)
    }

    /// Returns the nearest walkable point in `RawUe2` coordinates within `radius` (and `min_clearance`).
    pub fn nearest_walkable_point_raw(
        &self,
        pos_raw: [f32; 3],
        radius: f32,
        min_clearance: f32,
    ) -> Option<[f32; 3]> {
        let nm = self.navmesh.as_ref()?;
        for (_pid, pt, tag, _score) in
            nm.collect_polys_in_radius_with_detail(pos_raw, radius, self.navmesh_detail.as_ref())
        {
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
