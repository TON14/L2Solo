#![forbid(unsafe_code)]

//! Zero-dependency, pure-safe-Rust runtime parser and query engine for `L2G2` v1.0 geodata.
//!
//! Designed for direct embedding in game servers and viewers without any external crates,
//! C/FFI, or memory mapping (`std` only, `#![forbid(unsafe_code)]`, Edition 2024).

pub mod bvh;
pub mod container;
pub mod crc32;
pub mod detail;
pub mod drops;
pub mod error;
pub mod navmesh;
pub mod types;
pub mod water;

pub use bvh::{
    BVH_FLAG_HAS_TRI_META, BVH_FLAG_NODE_F32, BVH_FLAG_VERT_F32, BVH_FLAG_VERT_TILE_LOCAL_U16,
    BVH_KNOWN_FLAGS, BVH_SUBHEADER_LEN, BvhData, BvhNodeF32, BvhNodeU16, BvhNodes, BvhStats,
    BvhVertexMode, BvhVertices, MAX_QUANT_ERR_LIMIT_UE2, SphereHit, TRAVERSAL_STACK_LEN,
    TRI_META_ALPHA_CUTOUT, TRI_META_KNOWN_MASK, TRI_META_NON_SOLID_FOLIAGE_OR_CLOTH,
    TRI_META_OPAQUE_SOLID, TRI_META_TRANSLUCENT_FX, TRI_META_TREE_TRUNK, TRI_META_TWO_SIDED,
};
pub use container::{
    EncodeHeaderParams, L2g2Header, L2g2Region, OFF_MESH_RECOVERY_TIERS, OffMeshRecovery,
    VerifiedContainer, encode_container, parse_and_verify_container,
};
pub use crc32::{crc32, crc32_update};
pub use detail::{
    DETAIL_DEFAULT_DRAPE_EPS_U, DETAIL_DESC_FLAG_EXACT_F32, DETAIL_DESC_FLAG_U16_INDICES,
    DETAIL_DESC_KNOWN_FLAGS, DETAIL_DESC_LEN, DETAIL_FLAT_OMIT_EPS_U, DETAIL_POLY_HEADER_LEN,
    DETAIL_Z_QUANT_STEP_U, DetailPolyDesc, DetailPolyHeader, NAVMESH_DETAIL_FORMAT_VERSION,
    NAVMESH_DETAIL_HEADER_LEN, NAVMESH_DETAIL_KNOWN_FLAGS, NAVMESH_DETAIL_MAGIC, NavMeshDetail,
    NavMeshDetailBuilder, PolyDetailInput,
};
pub use drops::{
    DROP_FLAG_BOT_ALLOWED, DROP_FLAG_WATER_DEEP, DROP_FLAG_WATER_SHALLOW, DROP_KNOWN_FLAGS,
    DROP_LINKS_FORMAT_VERSION, DROP_LINKS_HEADER_LEN, DROP_LINKS_MAGIC, DROP_RECORD_LEN, DropKind,
    DropLinksData, DropRecord, FALL_HEIGHT_U, LAND_Z_MATCH_TOL_U, MAX_DROP_RECORDS,
    MIN_DROP_HEIGHT_U, RDO1_KNOWN_FLAGS, edge_endpoints_and_outward_normal_xy, is_border_edge,
};
pub use error::{L2g2Error, Result};
pub use navmesh::{
    DEFAULT_MAX_ASTAR_NODES, DEFAULT_NEAREST_POLY_HALF_Z, MAX_BAND_LAYERS,
    MIN_RELOCATE_COMPONENT_POLYS, NAVMESH_FORMAT_VERSION, NAVMESH_HEADER_LEN, NAVMESH_MAGIC,
    NO_POLY_NEIGHBOR, NavMeshData, NavPathResult, NavPathSummary, NavPortal, NavVertex,
    POLY_FLAG_FLAT_SHORTCUT, POLY_FLAG_SKY_OCCLUDED, POLY_FLAG_SOURCE_KIND_MASK,
    POLY_FLAG_SOURCE_KIND_SHIFT, PORTAL_FLAG_SEAM, PORTAL_FLAG_VERTICAL, PolyInfo, PolyMeta,
    PolySourceKind, QueryScratch, RERECAST_MAX_LAYERS, RNM1_FLAG_HAS_SKY_OCCLUDED,
    RNM1_FLAG_HAS_SOURCE_KIND, RNM1_KNOWN_FLAGS, SRC_MASK_BLOCKING_VOLUME, SRC_MASK_BSP_WORLD,
    SRC_MASK_MOVER, SRC_MASK_STATIC_MESH, SRC_MASK_TERRAIN, ssfa_pull_into,
};
pub use types::{
    DismountOutcome, L2G2_DIR_ENTRY_LEN, L2G2_HEADER_LEN, L2G2_MAGIC, L2G2_SCHEMA_MAJOR,
    L2G2_SCHEMA_MINOR, L2G2_SECTION_ALIGN, MAX_REGION_BYTES, REGION_WORLD_SIZE, RayHit,
    SEC_FLAG_COMPRESSED, SEC_FLAG_REQUIRED, SEC_KNOWN_FLAGS, SECTION_KIND_DROP_LINKS,
    SECTION_KIND_METADATA_JSON, SECTION_KIND_NAVMESH, SECTION_KIND_NAVMESH_DETAIL,
    SECTION_KIND_SPAN_GRID, SECTION_KIND_STATIC_LOS_BVH, SECTION_KIND_WATER_VOLUMES,
    SERVER_Z_OFFSET, SectionDirEntry, SurfaceTag, ZFrame, raw_to_server_z, server_to_raw_z,
};
pub use water::{
    FLATNESS_EPS_U, SWIM_DEPTH_THRESHOLD, WATER_FLAG_HAS_KIND, WATER_FORMAT_VERSION,
    WATER_HEADER_LEN, WATER_KNOWN_FLAGS, WATER_MAGIC, WATER_SHAPE_CONVEX_PRISM,
    WATER_SHAPE_SLOPED_TRI_SOLID, WATER_SURFACE_BAND_Z, WATER_VERT_DEDUP_EPS_U, WaterKind,
    WaterVolumeRecord, WaterVolumeShape, WaterVolumesData,
};
