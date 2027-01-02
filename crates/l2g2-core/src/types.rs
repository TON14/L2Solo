//! Core constants, container identifiers, surface tags, and binary reading helpers.

use crate::error::{L2g2Error, Result};

/// Fixed `L2G2` container magic (`b"L2G2"`).
pub const L2G2_MAGIC: [u8; 4] = *b"L2G2";
pub const L2G2_SCHEMA_MAJOR: u16 = 1;
pub const L2G2_SCHEMA_MINOR: u16 = 0;
pub const L2G2_HEADER_LEN: usize = 64;
pub const L2G2_DIR_ENTRY_LEN: usize = 24;
pub const L2G2_SECTION_ALIGN: usize = 8;

/// Directory entry flag: reader must fail closed if this section kind is unknown.
pub const SEC_FLAG_REQUIRED: u16 = 1 << 0;
/// Directory entry flag: section payload is compressed (unsupported under compression=0).
pub const SEC_FLAG_COMPRESSED: u16 = 1 << 1;
pub const SEC_KNOWN_FLAGS: u16 = SEC_FLAG_REQUIRED | SEC_FLAG_COMPRESSED;

pub const SECTION_KIND_SPAN_GRID: u16 = 0x0001;
pub const SECTION_KIND_STATIC_LOS_BVH: u16 = 0x0002;
pub const SECTION_KIND_NAVMESH: u16 = 0x0003;
pub const SECTION_KIND_WATER_VOLUMES: u16 = 0x0004;
pub const SECTION_KIND_METADATA_JSON: u16 = 0x0005;
pub const SECTION_KIND_NAVMESH_DETAIL: u16 = 0x0006;
/// Optional directed one-way drop-links section (`RDO1`, never `SEC_FLAG_REQUIRED`).
pub const SECTION_KIND_DROP_LINKS: u16 = 0x0007;

/// Region width/height in raw UE2 world units.
pub const REGION_WORLD_SIZE: i32 = 32_768;

/// Explicit vertical offset between server standing coordinates and raw UE2 coordinates:
/// `server_z = raw_z + SERVER_Z_OFFSET`, `raw_z = server_z - SERVER_Z_OFFSET`.
pub const SERVER_Z_OFFSET: f32 = 26.0;

/// Safety cap for `L2g2Region::from_file` (512 MiB covers even offline `--include-span-grid` packs).
pub const MAX_REGION_BYTES: u64 = 512 * 1024 * 1024;

/// Converts raw UE2 Z coordinate to server standing Z (`raw_z + 26.0`).
#[inline]
pub const fn raw_to_server_z(raw_z: f32) -> f32 {
    raw_z + SERVER_Z_OFFSET
}

/// Converts server standing Z coordinate to raw UE2 Z (`server_z - 26.0`).
#[inline]
pub const fn server_to_raw_z(server_z: f32) -> f32 {
    server_z - SERVER_Z_OFFSET
}

/// Explicit vertical coordinate frame stored in the container header.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZFrame {
    RawUe2 = 0,
    StandingPlus26 = 1,
}

impl ZFrame {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Self::RawUe2),
            1 => Ok(Self::StandingPlus26),
            _ => Err(L2g2Error::format(format!("invalid L2G2 z_frame enum value: {v}"))),
        }
    }
}

/// Directory entry locating a section payload inside an `L2G2` container.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SectionDirEntry {
    pub kind: u16,
    pub flags: u16,
    pub crc32: u32,
    pub offset: u64,
    pub stored_len: u32,
    pub decoded_len: u32,
}

/// Canonical `L2G2` v1.0 surface classification tags (`0..=5`).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SurfaceTag {
    Walkable = 0,
    Ramp = 1,
    Bridge = 2,
    DetachedFlat = 3,
    Roof = 4,
    WaterBed = 5,
}

impl SurfaceTag {
    #[inline]
    pub const fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Self::Walkable),
            1 => Ok(Self::Ramp),
            2 => Ok(Self::Bridge),
            3 => Ok(Self::DetachedFlat),
            4 => Ok(Self::Roof),
            5 => Ok(Self::WaterBed),
            _ => Err(L2g2Error::InvalidSurfaceTag(v)),
        }
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Walkable => "walkable",
            Self::Ramp => "ramp",
            Self::Bridge => "bridge",
            Self::DetachedFlat => "detached_flat",
            Self::Roof => "roof",
            Self::WaterBed => "water_bed",
        }
    }

    /// Returns `true` only for surfaces safe to land on after wyvern dismount
    /// (`Walkable | Ramp | Bridge`). Strictly rejects `Roof`, `DetachedFlat`, and `WaterBed`.
    #[inline]
    pub const fn is_safe_landing(&self) -> bool {
        matches!(self, Self::Walkable | Self::Ramp | Self::Bridge)
    }

    /// Returns `true` for navigable terrain/water-bed surfaces.
    #[inline]
    pub const fn is_walkable(&self) -> bool {
        matches!(
            self,
            Self::Walkable | Self::Ramp | Self::Bridge | Self::WaterBed
        )
    }
}

/// Result of a safe wyvern dismount landing query.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DismountOutcome {
    /// Current XY column is safe to land at `z` (in query coordinate frame).
    Allow { z: f32, tag: SurfaceTag },
    /// Direct drop was unsafe (e.g. roof/detached flat/water/blocked); relocate nearby.
    Relocate {
        x: f32,
        y: f32,
        z: f32,
        tag: SurfaceTag,
    },
    /// No safe walkable landing spot was found within `search_radius`.
    Deny,
}

/// Result of a nearest-hit raycast query in `STATIC_LOS_BVH`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RayHit {
    pub t: f32,
    pub point: [f32; 3],
    pub tri_index: u32,
    pub normal: [f32; 3],
}

#[inline]
pub fn read_u16(b: &[u8], off: usize) -> Result<u16> {
    let end = off
        .checked_add(2)
        .ok_or_else(|| L2g2Error::format("u16 read offset overflow"))?;
    let s = b
        .get(off..end)
        .ok_or_else(|| L2g2Error::format(format!("unexpected EOF reading u16 at {off}")))?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

#[inline]
pub fn read_i16(b: &[u8], off: usize) -> Result<i16> {
    Ok(read_u16(b, off)? as i16)
}

#[inline]
pub fn read_u32(b: &[u8], off: usize) -> Result<u32> {
    let end = off
        .checked_add(4)
        .ok_or_else(|| L2g2Error::format("u32 read offset overflow"))?;
    let s = b
        .get(off..end)
        .ok_or_else(|| L2g2Error::format(format!("unexpected EOF reading u32 at {off}")))?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

#[inline]
pub fn read_i32(b: &[u8], off: usize) -> Result<i32> {
    Ok(read_u32(b, off)? as i32)
}

#[inline]
pub fn read_u64(b: &[u8], off: usize) -> Result<u64> {
    let end = off
        .checked_add(8)
        .ok_or_else(|| L2g2Error::format("u64 read offset overflow"))?;
    let s = b
        .get(off..end)
        .ok_or_else(|| L2g2Error::format(format!("unexpected EOF reading u64 at {off}")))?;
    Ok(u64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

#[inline]
pub fn read_f32(b: &[u8], off: usize) -> Result<f32> {
    Ok(f32::from_bits(read_u32(b, off)?))
}

#[inline]
pub const fn align_up(value: usize, align: usize) -> usize {
    (value + align - 1) & !(align - 1)
}
