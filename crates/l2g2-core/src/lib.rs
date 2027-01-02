#![forbid(unsafe_code)]

//! Zero-dependency, pure-safe-Rust runtime parser and query engine for `L2G2` v1.0 geodata.
//!
//! Designed for direct embedding in game servers and viewers without any external crates,
//! C/FFI, or memory mapping (`std` only, `#![forbid(unsafe_code)]`, Edition 2024).

pub mod bvh;
pub mod container;
pub mod crc32;
pub mod error;
pub mod navmesh;
pub mod types;

pub use bvh::{
    BVH_FLAG_HAS_TRI_META, BVH_FLAG_NODE_F32, BVH_FLAG_VERT_F32, BVH_FLAG_VERT_TILE_LOCAL_U16,
    BVH_KNOWN_FLAGS, BVH_SUBHEADER_LEN, BvhData, BvhNodeF32, BvhNodeU16, BvhNodes, BvhStats,
    BvhVertexMode, BvhVertices, MAX_QUANT_ERR_LIMIT_UE2, TRAVERSAL_STACK_LEN,
};
pub use container::{
    EncodeHeaderParams, L2g2Header, L2g2Region, VerifiedContainer, encode_container,
    parse_and_verify_container,
};
pub use crc32::{crc32, crc32_update};
pub use error::{L2g2Error, Result};
pub use navmesh::{
    DEFAULT_MAX_ASTAR_NODES, MAX_BAND_LAYERS, MIN_RELOCATE_COMPONENT_POLYS,
    NAVMESH_FORMAT_VERSION, NAVMESH_HEADER_LEN, NAVMESH_MAGIC, NO_POLY_NEIGHBOR, NavMeshData,
    NavPathResult, NavPortal, NavVertex, PORTAL_FLAG_SEAM, PORTAL_FLAG_VERTICAL, PolyInfo,
    PolyMeta, RERECAST_MAX_LAYERS,
};
pub use types::{
    DismountOutcome, L2G2_DIR_ENTRY_LEN, L2G2_HEADER_LEN, L2G2_MAGIC, L2G2_SCHEMA_MAJOR,
    L2G2_SCHEMA_MINOR, L2G2_SECTION_ALIGN, MAX_REGION_BYTES, REGION_WORLD_SIZE, RayHit,
    SEC_FLAG_COMPRESSED, SEC_FLAG_REQUIRED, SEC_KNOWN_FLAGS, SECTION_KIND_METADATA_JSON,
    SECTION_KIND_NAVMESH, SECTION_KIND_SPAN_GRID, SECTION_KIND_STATIC_LOS_BVH,
    SECTION_KIND_WATER_VOLUMES, SERVER_Z_OFFSET, SectionDirEntry, SurfaceTag, ZFrame,
    raw_to_server_z, server_to_raw_z,
};
