#![forbid(unsafe_code)]

use std::error::Error;

use l2g2_core::{
    BVH_FLAG_NODE_F32, BVH_FLAG_VERT_F32, BVH_FLAG_VERT_TILE_LOCAL_U16, BvhData, BvhNodeF32,
    BvhNodeU16, BvhNodes, BvhVertexMode, BvhVertices, DismountOutcome, EncodeHeaderParams,
    L2G2_DIR_ENTRY_LEN, L2G2_HEADER_LEN, L2G2_SCHEMA_MAJOR, L2G2_SCHEMA_MINOR,
    L2G2_SECTION_ALIGN, L2g2Error, L2g2Region, MAX_REGION_BYTES, NAVMESH_HEADER_LEN,
    NO_POLY_NEIGHBOR, NavMeshData, NavPortal, NavVertex, POLY_FLAG_SOURCE_KIND_MASK,
    POLY_FLAG_SOURCE_KIND_SHIFT, PORTAL_FLAG_VERTICAL, PolyMeta, PolySourceKind,
    REGION_WORLD_SIZE, RNM1_FLAG_HAS_SOURCE_KIND, SEC_FLAG_REQUIRED, SECTION_KIND_METADATA_JSON,
    SECTION_KIND_NAVMESH, SECTION_KIND_SPAN_GRID, SECTION_KIND_STATIC_LOS_BVH,
    SECTION_KIND_WATER_VOLUMES, SERVER_Z_OFFSET, SRC_MASK_BLOCKING_VOLUME, SRC_MASK_BSP_WORLD,
    SRC_MASK_MOVER, SRC_MASK_STATIC_MESH, SRC_MASK_TERRAIN, SurfaceTag, WaterVolumeRecord,
    WaterVolumeShape, WaterVolumesData, ZFrame, crc32, encode_container, raw_to_server_z,
    server_to_raw_z,
};

fn header_params(rx: u8, ry: u8, z_frame: ZFrame) -> EncodeHeaderParams {
    EncodeHeaderParams {
        schema_major: L2G2_SCHEMA_MAJOR,
        schema_minor: L2G2_SCHEMA_MINOR,
        rx,
        ry,
        z_frame,
        cs: 8,
        ch: 2,
        max_slope_deg_x100: 4557,
        min_clearance_u: 46,
        z_origin_raw: -500,
        z_span_raw: 1000,
    }
}

/// Builds a synthetic BVH with:
/// - walkable floor at `z=0` spanning `[0..=512, 0..=512]`
/// - sloped roof over `[64..=192, 64..=192]` rising from `z=120` to `z=260`
/// - detached flat roof slab over `[256..=384, 64..=192]` at `z=180`
fn build_synthetic_bvh(mode: BvhVertexMode, node_f32: bool) -> BvhData {
    let origin_min = [0.0f32, 0.0, 0.0];
    let aabb_max = [512.0f32, 512.0, 300.0];
    let (scale, inv_scale) = BvhData::compute_region_scaling(origin_min, aabb_max);
    let raw_verts: Vec<[f32; 3]> = vec![
        // Floor quad (tris 0, 1)
        [0.0, 0.0, 0.0],
        [512.0, 0.0, 0.0],
        [512.0, 512.0, 0.0],
        [0.0, 512.0, 0.0],
        // Sloped roof quad (tris 2, 3): steep slope `nz < 0.70`
        [64.0, 64.0, 120.0],
        [160.0, 64.0, 260.0],
        [160.0, 192.0, 260.0],
        [64.0, 192.0, 120.0],
        // Detached flat roof slab (tris 4, 5): horizontal `nz = 1.0`, no NavMesh poly
        [256.0, 64.0, 180.0],
        [384.0, 64.0, 180.0],
        [384.0, 192.0, 180.0],
        [256.0, 192.0, 180.0],
    ];
    let indices = vec![
        [0, 1, 2],
        [0, 2, 3],
        [4, 5, 6],
        [4, 6, 7],
        [8, 9, 10],
        [8, 10, 11],
    ];
    let vertices = match mode {
        BvhVertexMode::GlobalU16 => BvhVertices::GlobalU16(
            raw_verts
                .iter()
                .map(|v| {
                    [
                        ((v[0] - origin_min[0]) * inv_scale[0]).round().clamp(0.0, 65535.0) as u16,
                        ((v[1] - origin_min[1]) * inv_scale[1]).round().clamp(0.0, 65535.0) as u16,
                        ((v[2] - origin_min[2]) * inv_scale[2]).round().clamp(0.0, 65535.0) as u16,
                    ]
                })
                .collect(),
        ),
        BvhVertexMode::TileLocalU16 => BvhVertices::TileLocalU16 {
            local_scale: 0.5,
            chunk_origins: vec![[0.0, 0.0, 0.0]],
            chunk_vert_starts: vec![0],
            vertices: raw_verts
                .iter()
                .map(|v| {
                    [
                        (v[0] / 0.5).round() as u16,
                        (v[1] / 0.5).round() as u16,
                        (v[2] / 0.5).round() as u16,
                    ]
                })
                .collect(),
        },
        BvhVertexMode::F32 => BvhVertices::F32(raw_verts),
    };
    let nodes = if node_f32 {
        BvhNodes::F32(vec![BvhNodeF32 {
            min: origin_min,
            max: aabb_max,
            first_or_right: 0,
            count: indices.len() as u32,
        }])
    } else {
        BvhNodes::U16(vec![BvhNodeU16 {
            min: [0, 0, 0],
            max: [u16::MAX, u16::MAX, u16::MAX],
            first_or_right: 0,
            count: indices.len() as u32,
        }])
    };
    BvhData {
        origin_min,
        aabb_max,
        scale,
        inv_scale,
        max_quant_error_ue2: if mode == BvhVertexMode::F32 { 0.0 } else { 0.25 },
        max_depth: 0,
        nodes,
        vertices,
        indices,
        tri_meta: None,
        raw_vertex_count: 18,
    }
}

/// Builds a synthetic 2-poly walkable ground navmesh (`rx=20, ry=18` -> origin `(0, 0)`):
/// - poly 0: `[0..=256, 0..=512]` at `z=0` (`Walkable`)
/// - poly 1: `[256..=512, 0..=512]` at `z=0` (`Bridge`)
fn build_synthetic_navmesh() -> NavMeshData {
    let vertices = vec![
        NavVertex { x_cell: 0, y_cell: 0, z: 0 },
        NavVertex { x_cell: 32, y_cell: 0, z: 0 },
        NavVertex { x_cell: 32, y_cell: 64, z: 0 },
        NavVertex { x_cell: 0, y_cell: 64, z: 0 },
        NavVertex { x_cell: 64, y_cell: 0, z: 0 },
        NavVertex { x_cell: 64, y_cell: 64, z: 0 },
    ];
    let poly_vert_offsets = vec![0, 4, 8];
    let poly_verts = vec![0, 1, 2, 3, 1, 4, 5, 2];
    let poly_neighbors = vec![
        NO_POLY_NEIGHBOR,
        1,
        NO_POLY_NEIGHBOR,
        NO_POLY_NEIGHBOR,
        NO_POLY_NEIGHBOR,
        NO_POLY_NEIGHBOR,
        NO_POLY_NEIGHBOR,
        0,
    ];
    let poly_meta = vec![
        PolyMeta { surface_tag: SurfaceTag::Walkable as u8, flags: 0, band_id: 0 },
        PolyMeta { surface_tag: SurfaceTag::Bridge as u8, flags: 0, band_id: 0 },
    ];
    // 1x1 spatial grid covers the entire region for simplicity.
    let spatial_offsets = vec![0, 2];
    let spatial_polys = vec![0, 1];
    NavMeshData {
        rx: 20,
        ry: 18,
        cs: 8,
        ch: 2,
        flags: 0,
        max_climb: 20,
        min_clearance: 46,
        spatial_grid_side: 1,
        vertices,
        poly_vert_offsets,
        poly_verts,
        poly_neighbors,
        poly_meta,
        portals: Vec::new(),
        spatial_offsets,
        spatial_polys,
        band_count: 1,
        max_layers_observed: 1,
        max_raw_layers_in_section: 1,
        layers_dropped: 0,
        neighbor_links: 2,
        vertical_portals: 0,
        seam_portals: 0,
    }
}

fn encode_runtime_pack(bvh: &BvhData, nm: Option<&NavMeshData>, z_frame: ZFrame) -> Vec<u8> {
    let mut bvh_bytes = Vec::new();
    bvh.encode_payload(&mut bvh_bytes);
    let mut sections = vec![(SECTION_KIND_STATIC_LOS_BVH, SEC_FLAG_REQUIRED, bvh_bytes)];
    if let Some(nm) = nm {
        let mut nm_bytes = Vec::new();
        nm.encode_payload(&mut nm_bytes);
        sections.push((SECTION_KIND_NAVMESH, 0, nm_bytes));
    }
    sections.push((
        SECTION_KIND_METADATA_JSON,
        0,
        br#"{"pre_agg16u_navmesh":true}"#.to_vec(),
    ));
    encode_container(header_params(20, 18, z_frame), &sections)
}

fn recompute_outer_crcs(buf: &mut [u8]) {
    let sec_count = u16::from_le_bytes([buf[20], buf[21]]) as usize;
    let dir_end = L2G2_HEADER_LEN + sec_count * L2G2_DIR_ENTRY_LEN;
    let pcrc = crc32(&buf[dir_end..]);
    buf[28..32].copy_from_slice(&pcrc.to_le_bytes());
    buf[24..28].copy_from_slice(&0u32.to_le_bytes());
    let hcrc = crc32(&buf[0..L2G2_HEADER_LEN]);
    buf[24..28].copy_from_slice(&hcrc.to_le_bytes());
}

#[test]
fn runtime_roundtrip_without_span_grid_and_with_span_grid() {
    let bvh = build_synthetic_bvh(BvhVertexMode::GlobalU16, false);
    let nm = build_synthetic_navmesh();
    let bytes = encode_runtime_pack(&bvh, Some(&nm), ZFrame::RawUe2);
    let region = L2g2Region::from_bytes(&bytes).expect("decode runtime pack");
    assert_eq!(region.rx(), 20);
    assert_eq!(region.ry(), 18);
    assert_eq!(region.world_min_x(), 0);
    assert_eq!(region.world_min_y(), 0);
    assert_eq!(region.z_frame(), ZFrame::RawUe2);
    assert!(!region.has_span_grid());
    assert!(region.navmesh().is_some());
    assert_eq!(region.bvh_stats().vertex_mode, BvhVertexMode::GlobalU16);
    assert_eq!(region.bvh_stats().node_mode, "u16");
    assert_eq!(
        region.metadata_json(),
        Some(br#"{"pre_agg16u_navmesh":true}"#.as_slice())
    );
    assert!(region.ram_bytes() > 0);
    assert!(region.sections().iter().all(|s| s.offset % L2G2_SECTION_ALIGN as u64 == 0));

    // Offline pack containing SPAN_GRID sets `has_span_grid() == true` without inflating RAM.
    let mut bvh_bytes = Vec::new();
    bvh.encode_payload(&mut bvh_bytes);
    let bytes_with_sg = encode_container(
        header_params(20, 18, ZFrame::RawUe2),
        &[
            (SECTION_KIND_SPAN_GRID, SEC_FLAG_REQUIRED, vec![0u8; 16]),
            (SECTION_KIND_STATIC_LOS_BVH, SEC_FLAG_REQUIRED, bvh_bytes),
        ],
    );
    let r_sg = L2g2Region::from_bytes(&bytes_with_sg).expect("decode pack with span grid");
    assert!(r_sg.has_span_grid());
    assert!(r_sg.navmesh().is_none());
}

#[test]
fn rejects_corruption_truncation_trailing_frame_and_directory_errors() {
    let bvh = build_synthetic_bvh(BvhVertexMode::GlobalU16, false);
    let nm = build_synthetic_navmesh();
    let bytes = encode_runtime_pack(&bvh, Some(&nm), ZFrame::RawUe2);
    let baseline = L2g2Region::from_bytes(&bytes).expect("baseline");
    let off0 = baseline.sections()[0].offset as usize;
    let off1 = baseline.sections()[1].offset as usize;

    // Header CRC corruption
    let mut b = bytes.clone();
    b[10] ^= 0x01;
    assert!(matches!(L2g2Region::from_bytes(&b), Err(L2g2Error::CrcMismatch { scope: "header", .. })));

    // Payload CRC corruption (recompute header CRC only)
    let mut b = bytes.clone();
    b[off0 + 2] ^= 0x08;
    b[24..28].copy_from_slice(&0u32.to_le_bytes());
    let hcrc = crc32(&b[0..L2G2_HEADER_LEN]);
    b[24..28].copy_from_slice(&hcrc.to_le_bytes());
    assert!(matches!(L2g2Region::from_bytes(&b), Err(L2g2Error::CrcMismatch { scope: "payload", .. })));

    // Per-section CRC corruption (recompute outer header + payload CRCs)
    let mut b = bytes.clone();
    b[off0 + 2] ^= 0x04;
    recompute_outer_crcs(&mut b);
    let err = L2g2Region::from_bytes(&b).unwrap_err();
    assert!(err.to_string().contains("section 0x0002 CRC32"));

    // Truncated file & trailing garbage
    assert!(L2g2Region::from_bytes(&bytes[..bytes.len() - 1]).is_err());
    let mut trail = bytes.clone();
    trail.push(0xFF);
    assert!(L2g2Region::from_bytes(&trail).unwrap_err().to_string().contains("total_file_len"));

    // z_frame mismatch rejected fail-closed by `from_bytes`
    let plus26 = encode_runtime_pack(&bvh, Some(&nm), ZFrame::StandingPlus26);
    assert!(matches!(
        L2g2Region::from_bytes(&plus26),
        Err(L2g2Error::FrameMismatch {
            expected: ZFrame::RawUe2,
            actual: ZFrame::StandingPlus26
        })
    ));
    assert!(L2g2Region::from_bytes_expecting_frame(&plus26, ZFrame::StandingPlus26).is_ok());

    // Misaligned directory offset
    let mut b = bytes.clone();
    let e1 = L2G2_HEADER_LEN + L2G2_DIR_ENTRY_LEN;
    b[e1 + 8..e1 + 16].copy_from_slice(&((off1 + 1) as u64).to_le_bytes());
    recompute_outer_crcs(&mut b);
    assert!(L2g2Region::from_bytes(&b).unwrap_err().to_string().contains("not 8-byte aligned"));

    // Overlapping directory entries
    let mut b = bytes.clone();
    b[e1 + 8..e1 + 16].copy_from_slice(&(off0 as u64).to_le_bytes());
    recompute_outer_crcs(&mut b);
    assert!(L2g2Region::from_bytes(&b).unwrap_err().to_string().contains("overlapping"));

    // Duplicate section kind
    let mut b = bytes.clone();
    b[e1..e1 + 2].copy_from_slice(&SECTION_KIND_STATIC_LOS_BVH.to_le_bytes());
    recompute_outer_crcs(&mut b);
    assert!(L2g2Region::from_bytes(&b).unwrap_err().to_string().contains("duplicate section"));

    // Unknown REQUIRED section rejected vs unknown OPTIONAL skipped
    let mut bvh_bytes = Vec::new();
    bvh.encode_payload(&mut bvh_bytes);
    let opt = encode_container(
        header_params(20, 18, ZFrame::RawUe2),
        &[
            (SECTION_KIND_STATIC_LOS_BVH, SEC_FLAG_REQUIRED, bvh_bytes.clone()),
            (0x00EE, 0, b"future-optional".to_vec()),
        ],
    );
    assert_eq!(L2g2Region::from_bytes(&opt).expect("skip unknown optional").sections().len(), 2);

    let req = encode_container(
        header_params(20, 18, ZFrame::RawUe2),
        &[
            (SECTION_KIND_STATIC_LOS_BVH, SEC_FLAG_REQUIRED, bvh_bytes),
            (0x00EF, SEC_FLAG_REQUIRED, b"future-required".to_vec()),
        ],
    );
    assert!(matches!(L2g2Region::from_bytes(&req), Err(L2g2Error::UnsupportedSection(0x00EF))));

    // Missing STATIC_LOS_BVH rejected
    let no_bvh = encode_container(
        header_params(20, 18, ZFrame::RawUe2),
        &[(SECTION_KIND_METADATA_JSON, 0, b"{}".to_vec())],
    );
    assert!(L2g2Region::from_bytes(&no_bvh).unwrap_err().to_string().contains("STATIC_LOS_BVH"));

    // Verify Error + Display trait bounds
    let err: Box<dyn Error> = Box::new(L2g2Error::InvalidSurfaceTag(9));
    assert!(err.to_string().contains("9"));
    assert_eq!(MAX_REGION_BYTES, 512 * 1024 * 1024);
    assert_eq!(REGION_WORLD_SIZE, 32_768);
}

#[test]
fn rejects_invalid_surface_tags_6_to_255_in_navmesh_decode() {
    let nm = build_synthetic_navmesh();
    let mut payload = Vec::new();
    nm.encode_payload(&mut payload);
    // Offset of poly_meta array:
    // header + verts(6*6) + poly_vert_offsets(3*4) + poly_verts(8*4) + poly_neighbors(8*4)
    let meta_off = NAVMESH_HEADER_LEN + 6 * 6 + 3 * 4 + 8 * 4 + 8 * 4;
    for tag in 0u8..=5 {
        let mut p = payload.clone();
        p[meta_off] = tag;
        assert!(NavMeshData::decode_payload(&p).is_ok(), "tag {tag} must be valid");
    }
    for tag in 6u8..=255 {
        let mut p = payload.clone();
        p[meta_off] = tag;
        assert_eq!(
            NavMeshData::decode_payload(&p).unwrap_err(),
            L2g2Error::InvalidSurfaceTag(tag)
        );
    }
}

#[test]
fn bvh_tile_local_and_f32_modes_and_cycle_rejection() {
    for (mode, node_f32, expect_flag) in [
        (BvhVertexMode::TileLocalU16, false, BVH_FLAG_VERT_TILE_LOCAL_U16),
        (BvhVertexMode::F32, true, BVH_FLAG_VERT_F32 | BVH_FLAG_NODE_F32),
    ] {
        let bvh = build_synthetic_bvh(mode, node_f32);
        let mut payload = Vec::new();
        bvh.encode_payload(&mut payload);
        let stored_flags = u32::from_le_bytes(payload[12..16].try_into().unwrap());
        assert_eq!(stored_flags, expect_flag);
        let bytes = encode_runtime_pack(&bvh, None, ZFrame::RawUe2);
        let region = L2g2Region::from_bytes(&bytes).expect("decode fallback mode");
        assert_eq!(region.bvh_stats().vertex_mode, mode);
        assert!(region.has_ceiling_within_raw([120.0, 120.0, 0.0], 300.0));
        assert!(!region.has_ceiling_within_raw([450.0, 450.0, 0.0], 300.0));
        assert!(!region.has_line_of_sight_raw([120.0, 120.0, 20.0], [120.0, 120.0, 280.0], 0.0));
        assert!(region.raycast_raw([450.0, 450.0, 100.0], [450.0, 450.0, -50.0]).is_some());
    }

    // Reject self-loop / backward internal node link in BVH2.
    let bad_bvh = BvhData {
        origin_min: [0.0; 3],
        aabb_max: [10.0; 3],
        scale: [1.0; 3],
        inv_scale: [1.0; 3],
        max_quant_error_ue2: 0.0,
        max_depth: 0,
        nodes: BvhNodes::U16(vec![
            BvhNodeU16 { min: [0; 3], max: [10; 3], first_or_right: 0, count: 0 },
            BvhNodeU16 { min: [0; 3], max: [10; 3], first_or_right: 0, count: 1 },
        ]),
        vertices: BvhVertices::GlobalU16(vec![[0, 0, 0], [1, 0, 0], [0, 1, 0]]),
        indices: vec![[0, 1, 2]],
        tri_meta: None,
        raw_vertex_count: 3,
    };
    let mut bad_payload = Vec::new();
    bad_bvh.encode_payload(&mut bad_payload);
    assert!(BvhData::decode_payload(&bad_payload).is_err());
}

#[test]
fn synthetic_70_layer_vertical_portal_traversal() {
    // Construct 70 stacked horizontal quads (`> RERECAST_MAX_LAYERS = 62`) split into 2 Z-bands
    // linked by bidirectional `PORTAL_FLAG_VERTICAL` portals.
    let layers = 70usize;
    let mut vertices = Vec::with_capacity(layers * 4);
    let mut poly_vert_offsets = Vec::with_capacity(layers + 1);
    let mut poly_verts = Vec::with_capacity(layers * 4);
    let mut poly_neighbors = Vec::with_capacity(layers * 4);
    let mut poly_meta = Vec::with_capacity(layers);
    let mut portals = Vec::new();
    let mut spatial_polys = Vec::with_capacity(layers);
    poly_vert_offsets.push(0u32);

    for l in 0..layers {
        let z = (l as i16) * 80;
        let base = vertices.len() as u32;
        vertices.push(NavVertex { x_cell: 0, y_cell: 0, z });
        vertices.push(NavVertex { x_cell: 16, y_cell: 0, z });
        vertices.push(NavVertex { x_cell: 16, y_cell: 16, z });
        vertices.push(NavVertex { x_cell: 0, y_cell: 16, z });
        poly_verts.extend_from_slice(&[base, base + 1, base + 2, base + 3]);
        poly_vert_offsets.push(poly_verts.len() as u32);
        poly_neighbors.extend_from_slice(&[NO_POLY_NEIGHBOR; 4]);
        poly_meta.push(PolyMeta {
            surface_tag: SurfaceTag::Walkable as u8,
            flags: 0,
            band_id: if l < 35 { 0 } else { 1 },
        });
        spatial_polys.push(l as u32);
        if l + 1 < layers {
            let z_mid = z + 40;
            portals.push(NavPortal {
                from_poly: l as u32,
                to_poly: (l + 1) as u32,
                x_cell: 8,
                y_cell: 8,
                z_mid,
                flags: PORTAL_FLAG_VERTICAL,
            });
            portals.push(NavPortal {
                from_poly: (l + 1) as u32,
                to_poly: l as u32,
                x_cell: 8,
                y_cell: 8,
                z_mid,
                flags: PORTAL_FLAG_VERTICAL,
            });
        }
    }
    let nm = NavMeshData {
        rx: 20,
        ry: 18,
        cs: 8,
        ch: 2,
        flags: 0,
        max_climb: 20,
        min_clearance: 46,
        spatial_grid_side: 1,
        vertices,
        poly_vert_offsets,
        poly_verts,
        poly_neighbors,
        poly_meta,
        portals,
        spatial_offsets: vec![0, layers as u32],
        spatial_polys,
        band_count: 2,
        max_layers_observed: layers,
        max_raw_layers_in_section: layers,
        layers_dropped: 0,
        neighbor_links: 0,
        vertical_portals: (layers - 1) * 2,
        seam_portals: 0,
    };
    let mut payload = Vec::new();
    nm.encode_payload(&mut payload);
    let dec = NavMeshData::decode_payload(&payload).expect("decode 70-layer navmesh");
    assert_eq!(dec.max_layers_observed, 70);
    assert_eq!(dec.vertical_portals, 69 * 2);

    let res = dec
        .find_path([64.0, 64.0, 0.0], [64.0, 64.0, 69.0 * 80.0])
        .expect("traverse all 70 vertical layers");
    assert_eq!(res.poly_path.len(), 70);
    assert_eq!(res.poly_path[0], 0);
    assert_eq!(*res.poly_path.last().unwrap(), 69);
}

#[test]
fn dismount_floor_walk_straight_and_server_z_conversion() {
    assert_eq!(SERVER_Z_OFFSET, 26.0);
    assert_eq!(raw_to_server_z(100.0), 126.0);
    assert_eq!(server_to_raw_z(126.0), 100.0);

    let bvh = build_synthetic_bvh(BvhVertexMode::GlobalU16, false);
    let nm = build_synthetic_navmesh();
    let bytes = encode_runtime_pack(&bvh, Some(&nm), ZFrame::RawUe2);
    let region = L2g2Region::from_bytes(&bytes).expect("decode");

    // Safe open ground & bridge allowed
    assert!(SurfaceTag::Walkable.is_safe_landing());
    assert!(SurfaceTag::Ramp.is_safe_landing());
    assert!(SurfaceTag::Bridge.is_safe_landing());
    assert!(!SurfaceTag::DetachedFlat.is_safe_landing());
    assert!(!SurfaceTag::Roof.is_safe_landing());
    assert!(!SurfaceTag::WaterBed.is_safe_landing());

    match region.safe_dismount_landing_raw([40.0, 40.0, 300.0], 46.0, 0.0) {
        DismountOutcome::Allow { z, tag } => {
            assert!(z.abs() < 1e-3 && tag == SurfaceTag::Walkable);
        }
        other => panic!("expected Allow on walkable ground, got {other:?}"),
    }
    match region.safe_dismount_landing_server([450.0, 450.0, 326.0], 46.0, 0.0) {
        DismountOutcome::Allow { z, tag } => {
            assert!((z - 26.0).abs() < 1e-3 && tag == SurfaceTag::Bridge);
        }
        other => panic!("expected Allow on bridge, got {other:?}"),
    }

    // Sloped roof strictly denied with radius 0, relocated with positive radius
    assert_eq!(
        region.safe_dismount_landing_raw([112.0, 128.0, 400.0], 46.0, 0.0),
        DismountOutcome::Deny
    );
    match region.safe_dismount_landing_raw([112.0, 128.0, 400.0], 46.0, 256.0) {
        DismountOutcome::Relocate { z, tag, .. } => {
            assert!(tag.is_safe_landing());
            assert!(z.abs() < 1.0);
        }
        other => panic!("expected Relocate off sloped roof, got {other:?}"),
    }

    // Detached flat slab strictly denied with radius 0, relocated with positive radius
    assert_eq!(
        region.safe_dismount_landing_raw([320.0, 128.0, 400.0], 46.0, 0.0),
        DismountOutcome::Deny
    );
    match region.safe_dismount_landing_server([320.0, 128.0, 426.0], 46.0, 256.0) {
        DismountOutcome::Relocate { z, tag, .. } => {
            assert!(tag.is_safe_landing());
            assert!((z - 26.0).abs() < 1.0);
        }
        other => panic!("expected Relocate off detached flat, got {other:?}"),
    }

    // Floor Z tags: walkable ground stays Walkable; non-NavMesh hits (steep or flat)
    // classify as non-walkable DetachedFlat (never falsely labeled Roof).
    let (fz_g, tg_g) = region.floor_z_raw(40.0, 40.0, 10.0, 20.0).unwrap();
    assert!(fz_g.abs() < 1.0 && tg_g == SurfaceTag::Walkable);
    let (fz_r, tg_r) = region.floor_z_raw(112.0, 128.0, 300.0, 50.0).unwrap();
    assert!(
        fz_r > 120.0
            && fz_r < 260.0
            && tg_r == SurfaceTag::DetachedFlat
            && !tg_r.is_safe_landing()
            && !tg_r.is_walkable()
    );
    let (fz_d, tg_d) = region.floor_z_raw(320.0, 128.0, 250.0, 50.0).unwrap();
    assert!((fz_d - 180.0).abs() < 1.0 && tg_d == SurfaceTag::DetachedFlat);

    // Server-frame wrappers shift by +26u consistently
    let (sz, stg) = region.floor_z_server(40.0, 40.0, 36.0, 20.0).unwrap();
    assert!((sz - 26.0).abs() < 1.0 && stg == SurfaceTag::Walkable);

    // Pathfinding, walk straight, nearest walkable, poly picking
    let path = region
        .find_path_raw([40.0, 350.0, 0.0], [450.0, 350.0, 0.0], 46.0, 1024)
        .expect("path");
    assert_eq!(path.len(), 2);
    let spath = region
        .find_path_server([40.0, 350.0, 26.0], [450.0, 350.0, 26.0], 46.0, 1024)
        .expect("server path");
    assert!((spath[0][2] - 26.0).abs() < 1e-3);

    assert!(region.can_walk_straight_raw([40.0, 350.0, 0.0], [450.0, 350.0, 0.0], 46.0));
    assert!(!region.can_walk_straight_raw([40.0, 350.0, 0.0], [700.0, 350.0, 0.0], 46.0));
    assert!(region.can_walk_straight_server([40.0, 350.0, 26.0], [450.0, 350.0, 26.0], 46.0));

    let nw = region.nearest_walkable_point_raw([600.0, 350.0, 0.0], 200.0, 46.0).unwrap();
    assert!(nw[0] <= 512.0);
    let nws = region.nearest_walkable_point_server([600.0, 350.0, 26.0], 200.0, 46.0).unwrap();
    assert!((nws[2] - 26.0).abs() < 1.0);

    let pid = region.pick_poly_raw([40.0, 40.0, 0.0], 64.0).expect("pick poly");
    assert_eq!(pid, 0);
    let info = region.poly_info(pid).expect("poly info");
    assert_eq!(info.surface_tag, SurfaceTag::Walkable);
    assert_eq!(info.min_clearance, 46);
    assert_eq!(info.vert_indices.len(), 4);

    let hit = region
        .raycast_server([450.0, 450.0, 126.0], [450.0, 450.0, -24.0])
        .expect("server raycast hit");
    assert!((hit.point[2] - 26.0).abs() < 1.0);
    assert!(region.has_line_of_sight_server([40.0, 40.0, 26.0], [450.0, 450.0, 26.0], 40.0));
    assert!(region.has_ceiling_within_server([112.0, 128.0, 26.0], 300.0));
    assert!(!region.has_ceiling_within_server([450.0, 450.0, 26.0], 300.0));

    // Missing file returns clean L2g2Error::Io
    let missing = std::env::temp_dir().join("l2g2-core-missing-fixture.l2g2");
    assert!(matches!(L2g2Region::from_file(missing), Err(L2g2Error::Io(_))));
}

#[test]
fn dismount_filters_isolated_ramp_island_and_relocates_to_connected_ground() {
    // Full-sized synthetic navmesh (72 connected Walkable polys at z=0) plus:
    // - isolated 1-poly Ramp island at z=400 directly above ground center
    // - isolated 2-poly Walkable island at z=160 nearby
    let cols = 8u16;
    let rows = 9u16; // 72 >= MIN_RELOCATE_COMPONENT_POLYS (64)
    let mut vertices = Vec::new();
    let mut poly_vert_offsets = vec![0u32];
    let mut poly_verts = Vec::new();
    let mut poly_neighbors = Vec::new();
    let mut poly_meta = Vec::new();
    let mut spatial_polys = Vec::new();
    let cell_w = 8u16; // 64u per poly (cs=8)

    for gy in 0..rows {
        for gx in 0..cols {
            let pid = (gy * cols + gx) as u32;
            let x0 = gx * cell_w;
            let y0 = gy * cell_w;
            let base = vertices.len() as u32;
            vertices.push(NavVertex { x_cell: x0, y_cell: y0, z: 0 });
            vertices.push(NavVertex { x_cell: x0 + cell_w, y_cell: y0, z: 0 });
            vertices.push(NavVertex { x_cell: x0 + cell_w, y_cell: y0 + cell_w, z: 0 });
            vertices.push(NavVertex { x_cell: x0, y_cell: y0 + cell_w, z: 0 });
            poly_verts.extend_from_slice(&[base, base + 1, base + 2, base + 3]);
            poly_vert_offsets.push(poly_verts.len() as u32);
            let n_s = if gy > 0 { pid - u32::from(cols) } else { NO_POLY_NEIGHBOR };
            let n_e = if gx + 1 < cols { pid + 1 } else { NO_POLY_NEIGHBOR };
            let n_n = if gy + 1 < rows { pid + u32::from(cols) } else { NO_POLY_NEIGHBOR };
            let n_w = if gx > 0 { pid - 1 } else { NO_POLY_NEIGHBOR };
            poly_neighbors.extend_from_slice(&[n_s, n_e, n_n, n_w]);
            poly_meta.push(PolyMeta {
                surface_tag: SurfaceTag::Walkable as u8,
                flags: 0,
                band_id: 0,
            });
            spatial_polys.push(pid);
        }
    }

    // Isolated Ramp island at z=400 over [192..=256, 192..=256] (world coords).
    let ramp_pid = poly_meta.len() as u32;
    let rbase = vertices.len() as u32;
    vertices.push(NavVertex { x_cell: 24, y_cell: 24, z: 400 });
    vertices.push(NavVertex { x_cell: 32, y_cell: 24, z: 400 });
    vertices.push(NavVertex { x_cell: 32, y_cell: 32, z: 400 });
    vertices.push(NavVertex { x_cell: 24, y_cell: 32, z: 400 });
    poly_verts.extend_from_slice(&[rbase, rbase + 1, rbase + 2, rbase + 3]);
    poly_vert_offsets.push(poly_verts.len() as u32);
    poly_neighbors.extend_from_slice(&[NO_POLY_NEIGHBOR; 4]);
    poly_meta.push(PolyMeta {
        surface_tag: SurfaceTag::Ramp as u8,
        flags: 0,
        band_id: 1,
    });
    spatial_polys.push(ramp_pid);

    // Isolated Walkable island at z=160 over [256..=320, 192..=256].
    let isl_pid = poly_meta.len() as u32;
    let ibase = vertices.len() as u32;
    vertices.push(NavVertex { x_cell: 32, y_cell: 24, z: 160 });
    vertices.push(NavVertex { x_cell: 40, y_cell: 24, z: 160 });
    vertices.push(NavVertex { x_cell: 40, y_cell: 32, z: 160 });
    vertices.push(NavVertex { x_cell: 32, y_cell: 32, z: 160 });
    poly_verts.extend_from_slice(&[ibase, ibase + 1, ibase + 2, ibase + 3]);
    poly_vert_offsets.push(poly_verts.len() as u32);
    poly_neighbors.extend_from_slice(&[NO_POLY_NEIGHBOR; 4]);
    poly_meta.push(PolyMeta {
        surface_tag: SurfaceTag::Walkable as u8,
        flags: 0,
        band_id: 1,
    });
    spatial_polys.push(isl_pid);

    // Far isolated Ramp island at z=400 over [1200..=1264, 1200..=1264] (>640u away from ground).
    let far_pid = poly_meta.len() as u32;
    let fbase = vertices.len() as u32;
    vertices.push(NavVertex { x_cell: 150, y_cell: 150, z: 400 });
    vertices.push(NavVertex { x_cell: 158, y_cell: 150, z: 400 });
    vertices.push(NavVertex { x_cell: 158, y_cell: 158, z: 400 });
    vertices.push(NavVertex { x_cell: 150, y_cell: 158, z: 400 });
    poly_verts.extend_from_slice(&[fbase, fbase + 1, fbase + 2, fbase + 3]);
    poly_vert_offsets.push(poly_verts.len() as u32);
    poly_neighbors.extend_from_slice(&[NO_POLY_NEIGHBOR; 4]);
    poly_meta.push(PolyMeta {
        surface_tag: SurfaceTag::Ramp as u8,
        flags: 0,
        band_id: 1,
    });
    spatial_polys.push(far_pid);

    let nm = NavMeshData {
        rx: 20,
        ry: 18,
        cs: 8,
        ch: 2,
        flags: 0,
        max_climb: 20,
        min_clearance: 46,
        spatial_grid_side: 1,
        vertices,
        poly_vert_offsets,
        poly_verts,
        poly_neighbors,
        poly_meta,
        portals: Vec::new(),
        spatial_offsets: vec![0, spatial_polys.len() as u32],
        spatial_polys,
        band_count: 2,
        max_layers_observed: 2,
        max_raw_layers_in_section: 2,
        layers_dropped: 0,
        neighbor_links: 0,
        vertical_portals: 0,
        seam_portals: 0,
    };

    // BVH contains floor quad [0..=512, 0..=576] at z=0 and roof quad over [192..=256, 192..=256] at z=400.
    let origin_min = [0.0f32, 0.0, 0.0];
    let aabb_max = [1400.0f32, 1400.0, 500.0];
    let (scale, inv_scale) = BvhData::compute_region_scaling(origin_min, aabb_max);
    let raw_verts = vec![
        [0.0, 0.0, 0.0],
        [512.0, 0.0, 0.0],
        [512.0, 576.0, 0.0],
        [0.0, 576.0, 0.0],
        [192.0, 192.0, 400.0],
        [256.0, 192.0, 400.0],
        [256.0, 256.0, 400.0],
        [192.0, 256.0, 400.0],
    ];
    let indices = vec![[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7]];
    let bvh = BvhData {
        origin_min,
        aabb_max,
        scale,
        inv_scale,
        max_quant_error_ue2: 0.0,
        max_depth: 0,
        nodes: BvhNodes::F32(vec![BvhNodeF32 {
            min: origin_min,
            max: aabb_max,
            first_or_right: 0,
            count: indices.len() as u32,
        }]),
        vertices: BvhVertices::F32(raw_verts),
        indices,
        tri_meta: None,
        raw_vertex_count: 12,
    };

    let bytes = encode_runtime_pack(&bvh, Some(&nm), ZFrame::RawUe2);
    let region = L2g2Region::from_bytes(&bytes).expect("decode region");
    assert!(nm.is_in_safe_component(0, l2g2_core::MIN_RELOCATE_COMPONENT_POLYS));
    assert!(!nm.is_in_safe_component(ramp_pid, l2g2_core::MIN_RELOCATE_COMPONENT_POLYS));
    assert!(!nm.is_in_safe_component(isl_pid, l2g2_core::MIN_RELOCATE_COMPONENT_POLYS));

    // Drop above isolated Ramp island at z=400 must reject direct Allow and relocate to z=0 Walkable.
    match region.safe_dismount_landing_raw([224.0, 224.0, 480.0], 46.0, 640.0) {
        DismountOutcome::Relocate { x, y, z, tag } => {
            assert_eq!(tag, SurfaceTag::Walkable);
            assert!(z.abs() < 1.0, "expected ground z=0, got {z}");
            assert!((x - 224.0).hypot(y - 224.0) <= 64.0);
        }
        other => panic!("expected Relocate to connected Walkable ground, got {other:?}"),
    }

    // Far isolated Ramp island with no connected ground within radius must Deny.
    assert_eq!(
        region.safe_dismount_landing_raw([1232.0, 1232.0, 480.0], 46.0, 300.0),
        DismountOutcome::Deny
    );
}

#[test]
fn floor_z_skips_overhead_lintel_and_walk_ignores_own_step_floor() {
    // Walkable floor at z=8 in BVH with a NavMesh poly slightly below at z=0 (8u delta),
    // plus an overhead lintel slab at z=58 (50u gap above floor; no NavMesh poly -> DetachedFlat).
    let origin_min = [0.0f32, 0.0, 0.0];
    let aabb_max = [256.0f32, 256.0, 128.0];
    let (scale, inv_scale) = BvhData::compute_region_scaling(origin_min, aabb_max);
    let raw_verts = vec![
        [0.0, 0.0, 8.0],
        [256.0, 0.0, 8.0],
        [256.0, 256.0, 8.0],
        [0.0, 256.0, 8.0],
        [64.0, 64.0, 58.0],
        [192.0, 64.0, 58.0],
        [192.0, 192.0, 58.0],
        [64.0, 192.0, 58.0],
    ];
    let indices = vec![[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7]];
    let bvh = BvhData {
        origin_min,
        aabb_max,
        scale,
        inv_scale,
        max_quant_error_ue2: 0.0,
        max_depth: 0,
        nodes: BvhNodes::F32(vec![BvhNodeF32 {
            min: origin_min,
            max: aabb_max,
            first_or_right: 0,
            count: indices.len() as u32,
        }]),
        vertices: BvhVertices::F32(raw_verts),
        indices,
        tri_meta: None,
        raw_vertex_count: 12,
    };
    let vertices = vec![
        NavVertex { x_cell: 0, y_cell: 0, z: 0 },
        NavVertex { x_cell: 32, y_cell: 0, z: 0 },
        NavVertex { x_cell: 32, y_cell: 32, z: 0 },
        NavVertex { x_cell: 0, y_cell: 32, z: 0 },
    ];
    let nm = NavMeshData {
        rx: 20,
        ry: 18,
        cs: 8,
        ch: 2,
        flags: 0,
        max_climb: 20,
        min_clearance: 46,
        spatial_grid_side: 1,
        vertices,
        poly_vert_offsets: vec![0, 4],
        poly_verts: vec![0, 1, 2, 3],
        poly_neighbors: vec![NO_POLY_NEIGHBOR; 4],
        poly_meta: vec![PolyMeta {
            surface_tag: SurfaceTag::Walkable as u8,
            flags: 0,
            band_id: 0,
        }],
        portals: Vec::new(),
        spatial_offsets: vec![0, 1],
        spatial_polys: vec![0],
        band_count: 1,
        max_layers_observed: 1,
        max_raw_layers_in_section: 1,
        layers_dropped: 0,
        neighbor_links: 0,
        vertical_portals: 0,
        seam_portals: 0,
    };
    let region =
        L2g2Region::from_bytes(&encode_runtime_pack(&bvh, Some(&nm), ZFrame::RawUe2)).unwrap();

    // Even with max_probe_up=64 (> lintel z=56), floor_z_raw skips the non-walkable lintel.
    for probe_up in [32.0, 64.0] {
        let (fz, tag) = region
            .floor_z_raw(128.0, 128.0, 8.0, probe_up)
            .expect("floor under lintel");
        assert_eq!(tag, SurfaceTag::Walkable, "probe_up={probe_up}");
        assert!((fz - 8.0).abs() < 1.0, "probe_up={probe_up}, got fz={fz}");
    }
    // Skill 2025 ceiling check still detects the lintel overhead.
    assert!(region.has_ceiling_within_raw([128.0, 128.0, 8.0], 300.0));
    // Straight walk across the NavMesh poly sitting 8u below BVH z=8 must NOT treat its own floor as a ceiling.
    assert!(region.can_walk_straight_raw([100.0, 128.0, 8.0], [160.0, 128.0, 8.0], 46.0));
    // Negative control: requiring 60u clearance (< 48u gap between z=8 floor and z=56 lintel) still blocks.
    assert!(!region.can_walk_straight_raw([100.0, 128.0, 8.0], [160.0, 128.0, 8.0], 60.0));
}

#[test]
fn floor_z_raw_does_not_drop_through_bridge_bvh_seam() {
    // Deep valley floor at z=-3000 plus a narrow split bridge deck at z=0 leaving
    // a BVH ray gap around x=128 (mimicking Aden bridge seam drop over deep terrain).
    let origin_min = [0.0f32, 0.0, -3000.0];
    let aabb_max = [256.0f32, 256.0, 128.0];
    let (scale, inv_scale) = BvhData::compute_region_scaling(origin_min, aabb_max);
    let verts = vec![
        // Deep floor (-3000)
        [0.0, 0.0, -3000.0],
        [256.0, 0.0, -3000.0],
        [256.0, 256.0, -3000.0],
        [0.0, 256.0, -3000.0],
        // Bridge left slab x=[0..124]
        [0.0, 0.0, 0.0],
        [124.0, 0.0, 0.0],
        [124.0, 256.0, 0.0],
        [0.0, 256.0, 0.0],
        // Bridge right slab x=[132..256] (8u seam gap around x=128)
        [132.0, 0.0, 0.0],
        [256.0, 0.0, 0.0],
        [256.0, 256.0, 0.0],
        [132.0, 256.0, 0.0],
    ];
    let indices = vec![[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7], [8, 9, 10], [8, 10, 11]];
    let bvh = BvhData {
        origin_min,
        aabb_max,
        scale,
        inv_scale,
        max_quant_error_ue2: 0.0,
        max_depth: 0,
        nodes: BvhNodes::F32(vec![BvhNodeF32 {
            min: origin_min,
            max: aabb_max,
            first_or_right: 0,
            count: indices.len() as u32,
        }]),
        vertices: BvhVertices::F32(verts),
        indices,
        tri_meta: None,
        raw_vertex_count: 18,
    };
    let nm = NavMeshData {
        rx: 20,
        ry: 18,
        cs: 16,
        ch: 4,
        flags: 0,
        max_climb: 20,
        min_clearance: 46,
        spatial_grid_side: 1,
        vertices: vec![
            // Poly 0: continuous Bridge deck covering [0..256] at z=0
            NavVertex { x_cell: 0, y_cell: 0, z: 0 },
            NavVertex { x_cell: 16, y_cell: 0, z: 0 },
            NavVertex { x_cell: 16, y_cell: 16, z: 0 },
            NavVertex { x_cell: 0, y_cell: 16, z: 0 },
            // Poly 1: deep valley floor at z=-3000
            NavVertex { x_cell: 0, y_cell: 0, z: -3000 },
            NavVertex { x_cell: 16, y_cell: 0, z: -3000 },
            NavVertex { x_cell: 16, y_cell: 16, z: -3000 },
            NavVertex { x_cell: 0, y_cell: 16, z: -3000 },
        ],
        poly_vert_offsets: vec![0, 4, 8],
        poly_verts: vec![0, 1, 2, 3, 4, 5, 6, 7],
        poly_neighbors: vec![NO_POLY_NEIGHBOR; 8],
        poly_meta: vec![
            PolyMeta {
                surface_tag: SurfaceTag::Bridge.as_u8(),
                flags: 0,
                band_id: 0,
            },
            PolyMeta {
                surface_tag: SurfaceTag::Walkable.as_u8(),
                flags: 0,
                band_id: 1,
            },
        ],
        portals: Vec::new(),
        spatial_offsets: vec![0, 2],
        spatial_polys: vec![0, 1],
        band_count: 2,
        max_layers_observed: 2,
        max_raw_layers_in_section: 2,
        layers_dropped: 0,
        neighbor_links: 0,
        vertical_portals: 0,
        seam_portals: 0,
    };
    let region =
        L2g2Region::from_bytes(&encode_runtime_pack(&bvh, Some(&nm), ZFrame::RawUe2)).unwrap();

    // At the bridge seam x=128, raw BVH ray hits -3000, yet floor_z_raw stays on the Bridge at z=0.
    let raw_hit = region
        .raycast_raw([128.0, 128.0, 32.0], [128.0, 128.0, -3100.0])
        .expect("raw ray hits deep floor through seam");
    assert!((raw_hit.point[2] - (-3000.0)).abs() < 1.0);
    let (fz, tag) = region
        .floor_z_raw(128.0, 128.0, 0.0, 32.0)
        .expect("bridge floor");
    assert_eq!(tag, SurfaceTag::Bridge);
    assert!((fz - 0.0).abs() < 1.0, "must not drop through bridge seam, got {fz}");

    // Negative control: querying near the deep valley floor still returns z=-3000.
    let (low_z, low_tag) = region
        .floor_z_raw(128.0, 128.0, -3000.0, 32.0)
        .expect("deep floor");
    assert_eq!(low_tag, SurfaceTag::Walkable);
    assert!((low_z - (-3000.0)).abs() < 1.0, "deep query got {low_z}");
}

#[test]
fn hot_bvh_traversal_is_zero_alloc_by_construction() {
    // Under `#![forbid(unsafe_code)]`, `#[global_allocator]` is disallowed; verify the
    // hot BVH traversal implementation directly contains zero heap-allocating constructs.
    let src = include_str!("../src/bvh.rs");
    let hot_start = src.find("pub fn raycast(").expect("raycast fn");
    let hot_end = src.find("pub fn encode_payload(").expect("encode_payload fn");
    let hot_section = &src[hot_start..hot_end];
    for forbidden in [
        "Vec::", "vec!", "Box::", "HashMap", "BTreeMap", "HashSet", "String::", "to_vec",
        "to_owned", "format!", "clone(",
    ] {
        assert!(
            !hot_section.contains(forbidden),
            "hot BVH traversal must stay 0-alloc, found `{forbidden}`"
        );
    }

    let bvh = build_synthetic_bvh(BvhVertexMode::GlobalU16, false);
    let region = L2g2Region::from_bytes(&encode_runtime_pack(&bvh, None, ZFrame::RawUe2)).unwrap();
    for i in 0..1_000 {
        let x = 20.0 + (i % 450) as f32;
        let _ = region.raycast_raw([x, 128.0, 300.0], [x, 128.0, -10.0]);
        let _ = region.has_line_of_sight_raw([x, 40.0, 20.0], [480.0 - x * 0.5, 400.0, 20.0], 0.0);
        let _ = region.has_ceiling_within_raw([x, 128.0, 0.0], 300.0);
    }
}

#[test]
fn poly_source_kind_bit_layout_flags_and_legacy_compat() {
    assert_eq!(RNM1_FLAG_HAS_SOURCE_KIND, 1 << 0);
    assert_eq!(POLY_FLAG_SOURCE_KIND_SHIFT, 1);
    assert_eq!(POLY_FLAG_SOURCE_KIND_MASK, 0b0000_1110);

    // Bitmask mapping invariants.
    assert_eq!(PolySourceKind::from_src_mask(0), PolySourceKind::Unknown);
    assert_eq!(
        PolySourceKind::from_src_mask(SRC_MASK_TERRAIN),
        PolySourceKind::Terrain
    );
    assert_eq!(
        PolySourceKind::from_src_mask(SRC_MASK_STATIC_MESH),
        PolySourceKind::StaticMesh
    );
    assert_eq!(
        PolySourceKind::from_src_mask(SRC_MASK_BSP_WORLD),
        PolySourceKind::BspWorld
    );
    assert_eq!(
        PolySourceKind::from_src_mask(SRC_MASK_MOVER),
        PolySourceKind::Mover
    );
    assert_eq!(
        PolySourceKind::from_src_mask(SRC_MASK_BLOCKING_VOLUME),
        PolySourceKind::BlockingVolume
    );
    assert_eq!(
        PolySourceKind::from_src_mask(SRC_MASK_TERRAIN | SRC_MASK_STATIC_MESH),
        PolySourceKind::Mixed
    );
    assert_eq!(
        PolySourceKind::from_src_mask(0b1110_0000),
        PolySourceKind::Unknown
    );
    assert_eq!(
        PolySourceKind::from_src_mask(0b1000_0000 | SRC_MASK_BSP_WORLD),
        PolySourceKind::BspWorld
    );
    assert_eq!(PolySourceKind::from_u8(7), PolySourceKind::Reserved);
    assert_eq!(PolySourceKind::from_u8(255), PolySourceKind::Unknown);
    assert_eq!(PolySourceKind::StaticMesh.name(), "static_mesh");
    assert_eq!(PolySourceKind::BlockingVolume.name(), "blocking_volume");

    // Setting source_kind preserves unrelated flag bits (bit 0 and bits 4..=7).
    let mut meta = PolyMeta {
        surface_tag: SurfaceTag::Walkable.as_u8(),
        flags: 0b1011_0001,
        band_id: 3,
    };
    meta.set_source_kind(PolySourceKind::BspWorld);
    assert_eq!(meta.source_kind(), PolySourceKind::BspWorld);
    assert_eq!(meta.flags, 0b1011_0001 | (3 << 1));
    assert_eq!(meta.flags & 0b1111_0001, 0b1011_0001);

    // Roundtrip with RNM1_FLAG_HAS_SOURCE_KIND set.
    let bvh = build_synthetic_bvh(BvhVertexMode::GlobalU16, false);
    let mut nm = build_synthetic_navmesh();
    nm.flags = RNM1_FLAG_HAS_SOURCE_KIND;
    nm.poly_meta[0].set_source_kind(PolySourceKind::Terrain);
    nm.poly_meta[1].set_source_kind(PolySourceKind::StaticMesh);
    let mut nm_payload = Vec::new();
    nm.try_encode_payload(&mut nm_payload)
        .expect("try_encode_payload valid");
    let dec_nm = NavMeshData::decode_payload(&nm_payload).expect("decode valid source_kind");
    assert!(dec_nm.has_source_kind());
    assert_eq!(dec_nm.poly_source_kind(0), Some(PolySourceKind::Terrain));
    assert_eq!(dec_nm.poly_source_kind(1), Some(PolySourceKind::StaticMesh));
    assert_eq!(dec_nm.poly_source_kind(2), None);
    let counts = dec_nm.source_kind_counts();
    assert_eq!(counts[PolySourceKind::Terrain.as_u8() as usize], 1);
    assert_eq!(counts[PolySourceKind::StaticMesh.as_u8() as usize], 1);

    let region =
        L2g2Region::from_bytes(&encode_runtime_pack(&bvh, Some(&nm), ZFrame::RawUe2)).unwrap();
    assert!(region.has_source_kind());
    assert_eq!(region.poly_source_kind(0), Some(PolySourceKind::Terrain));
    assert_eq!(region.poly_source_kind(1), Some(PolySourceKind::StaticMesh));
    assert_eq!(region.poly_source_kind(99), None);

    // Reject unknown RNM1 header flags and Reserved (7) when HAS_SOURCE_KIND is set.
    let mut bad_hdr = nm.clone();
    bad_hdr.flags = 1 << 7;
    assert!(bad_hdr.try_encode_payload(&mut Vec::new()).is_err());
    let mut bad_hdr_bytes = nm_payload.clone();
    bad_hdr_bytes[9] = 1 << 1;
    assert!(NavMeshData::decode_payload(&bad_hdr_bytes).is_err());

    let mut bad_res = nm.clone();
    bad_res.poly_meta[0].set_source_kind(PolySourceKind::Reserved);
    assert!(bad_res.try_encode_payload(&mut Vec::new()).is_err());
    let mut bad_res_bytes = Vec::new();
    bad_res.encode_payload(&mut bad_res_bytes);
    assert!(NavMeshData::decode_payload(&bad_res_bytes).is_err());

    // Legacy RNM1 (flags == 0) remains readable and returns Unknown without misreading old flags.
    let mut legacy = build_synthetic_navmesh();
    legacy.flags = 0;
    legacy.poly_meta[0].flags = 0b0000_1110; // unrelated bits under legacy flags=0
    let leg_region =
        L2g2Region::from_bytes(&encode_runtime_pack(&bvh, Some(&legacy), ZFrame::RawUe2))
            .expect("legacy RNM1 decodes cleanly");
    assert!(!leg_region.has_source_kind());
    assert_eq!(
        leg_region.poly_source_kind(0),
        Some(PolySourceKind::Unknown)
    );
}

#[test]
fn l2g2_region_water_volumes_query_and_server_offset() {
    let bvh = build_synthetic_bvh(BvhVertexMode::GlobalU16, false);
    let mut bvh_payload = Vec::new();
    bvh.encode_payload(&mut bvh_payload);

    let water = WaterVolumesData {
        rx: 20,
        ry: 18,
        flags: 0,
        volumes: vec![WaterVolumeRecord {
            min: [0.0, 0.0, -500.0],
            max: [200.0, 200.0, -100.0],
            shape: WaterVolumeShape::ConvexPrism {
                z_ref: -100.0,
                slope_x: 0.0,
                slope_y: 0.0,
                verts_xy: vec![[0.0, 0.0], [200.0, 0.0], [200.0, 200.0], [0.0, 200.0]],
            },
        }],
    };
    let mut water_payload = Vec::new();
    water
        .try_encode_payload(&mut water_payload)
        .expect("encode water");

    let bytes = encode_container(
        header_params(20, 18, ZFrame::RawUe2),
        &[
            (SECTION_KIND_STATIC_LOS_BVH, SEC_FLAG_REQUIRED, bvh_payload.clone()),
            (SECTION_KIND_WATER_VOLUMES, 0, water_payload),
        ],
    );
    let region = L2g2Region::from_bytes(&bytes).expect("decode region with RWV1");
    assert_eq!(region.water_volumes().map(WaterVolumesData::len), Some(1));
    assert_eq!(region.water_volume_at(50.0, 50.0, -250.0), Some((-500.0, -100.0)));
    assert_eq!(region.water_volume_at(50.0, 50.0, -50.0), None);
    assert_eq!(
        region.water_volume_at_server(50.0, 50.0, -250.0 + SERVER_Z_OFFSET),
        Some((-500.0 + SERVER_Z_OFFSET, -100.0 + SERVER_Z_OFFSET))
    );
    assert_eq!(
        region.water_volume_at_server(50.0, 50.0, -90.0 + SERVER_Z_OFFSET),
        None
    );

    // Corrupt RWV1 section is rejected cleanly on load.
    let bad_bytes = encode_container(
        header_params(20, 18, ZFrame::RawUe2),
        &[
            (SECTION_KIND_STATIC_LOS_BVH, SEC_FLAG_REQUIRED, bvh_payload),
            (SECTION_KIND_WATER_VOLUMES, 0, b"BAD!".to_vec()),
        ],
    );
    assert!(L2g2Region::from_bytes(&bad_bytes).is_err());
}

#[test]
fn headroom_rejects_low_lintel_and_ceilings_and_walk_blocks_vertical_wall() {
    // Non-band-aid parity with feat-l2g2-backend (no ±28u widening):
    // NavMesh sits flat at z=0 across [0..256]^2; BVH exercises:
    // - Q0 [0..128, 0..128]: closed low lintel slab z=[8..10] (inside legacy ±12u snap window!)
    // - Q1 [128..256, 0..128]: ground at z=0 + closed low lintel slab z=[18..24]
    // - Q2 [0..128, 128..256]: ground at z=0 + downward-facing ceiling at z=20 (normal.z=-1)
    // - Q3 [128..256, 128..256]: ground at z=0 + single-sided upward ceiling at z=40 (<46u)
    //   and vertical wall at x=192, y=[128..256], z=[0..80].
    let origin_min = [0.0f32, 0.0, -4.0];
    let aabb_max = [256.0f32, 256.0, 128.0];
    let (scale, inv_scale) = BvhData::compute_region_scaling(origin_min, aabb_max);
    let verts = vec![
        // Q0 ground + low slab z=[8..10] testing underside guard inside ±12u
        [0.0, 0.0, 0.0],
        [128.0, 0.0, 0.0],
        [128.0, 128.0, 0.0],
        [0.0, 128.0, 0.0],
        [16.0, 16.0, 8.0],
        [112.0, 16.0, 8.0],
        [112.0, 112.0, 8.0],
        [16.0, 112.0, 8.0],
        [16.0, 16.0, 10.0],
        [112.0, 16.0, 10.0],
        [112.0, 112.0, 10.0],
        [16.0, 112.0, 10.0],
        // Q1 ground at z=0 + closed lintel z=[18..24]
        [128.0, 0.0, 0.0],
        [256.0, 0.0, 0.0],
        [256.0, 128.0, 0.0],
        [128.0, 128.0, 0.0],
        [140.0, 16.0, 18.0],
        [244.0, 16.0, 18.0],
        [244.0, 112.0, 18.0],
        [140.0, 112.0, 18.0],
        [140.0, 16.0, 24.0],
        [244.0, 16.0, 24.0],
        [244.0, 112.0, 24.0],
        [140.0, 112.0, 24.0],
        // Q2 ground at z=0 + downward-facing ceiling at z=20
        [0.0, 128.0, 0.0],
        [128.0, 128.0, 0.0],
        [128.0, 256.0, 0.0],
        [0.0, 256.0, 0.0],
        [16.0, 140.0, 20.0],
        [112.0, 140.0, 20.0],
        [112.0, 244.0, 20.0],
        [16.0, 244.0, 20.0],
        // Q3 ground at z=0 + upward ceiling at z=40 + vertical wall at x=192
        [128.0, 128.0, 0.0],
        [256.0, 128.0, 0.0],
        [256.0, 256.0, 0.0],
        [128.0, 256.0, 0.0],
        [140.0, 140.0, 40.0],
        [244.0, 140.0, 40.0],
        [244.0, 244.0, 40.0],
        [140.0, 244.0, 40.0],
        [192.0, 128.0, 0.0],
        [192.0, 256.0, 0.0],
        [192.0, 256.0, 80.0],
        [192.0, 128.0, 80.0],
    ];
    let indices = vec![
        [0, 1, 2], [0, 2, 3],
        [4, 6, 5], [4, 7, 6],
        [8, 9, 10], [8, 10, 11],
        [12, 13, 14], [12, 14, 15],
        [16, 18, 17], [16, 19, 18],
        [20, 21, 22], [20, 22, 23],
        [24, 25, 26], [24, 26, 27],
        [28, 30, 29], [28, 31, 30],
        [32, 33, 34], [32, 34, 35],
        [36, 37, 38], [36, 38, 39],
        [40, 41, 42], [40, 42, 43],
    ];
    let bvh = BvhData {
        origin_min,
        aabb_max,
        scale,
        inv_scale,
        max_quant_error_ue2: 0.0,
        max_depth: 0,
        nodes: BvhNodes::F32(vec![BvhNodeF32 {
            min: origin_min,
            max: aabb_max,
            first_or_right: 0,
            count: indices.len() as u32,
        }]),
        vertices: BvhVertices::F32(verts),
        indices,
        tri_meta: None,
        raw_vertex_count: 66,
    };
    let nm = NavMeshData {
        rx: 20,
        ry: 18,
        cs: 8,
        ch: 2,
        flags: 0,
        max_climb: 20,
        min_clearance: 46,
        spatial_grid_side: 1,
        vertices: vec![
            NavVertex { x_cell: 0, y_cell: 0, z: 0 },
            NavVertex { x_cell: 32, y_cell: 0, z: 0 },
            NavVertex { x_cell: 32, y_cell: 32, z: 0 },
            NavVertex { x_cell: 0, y_cell: 32, z: 0 },
        ],
        poly_vert_offsets: vec![0, 4],
        poly_verts: vec![0, 1, 2, 3],
        poly_neighbors: vec![NO_POLY_NEIGHBOR; 4],
        poly_meta: vec![PolyMeta {
            surface_tag: SurfaceTag::Walkable.as_u8(),
            flags: 0,
            band_id: 0,
        }],
        portals: Vec::new(),
        spatial_offsets: vec![0, 1],
        spatial_polys: vec![0],
        band_count: 1,
        max_layers_observed: 1,
        max_raw_layers_in_section: 1,
        layers_dropped: 0,
        neighbor_links: 0,
        vertical_portals: 0,
        seam_portals: 0,
    };
    let region =
        L2g2Region::from_bytes(&encode_runtime_pack(&bvh, Some(&nm), ZFrame::RawUe2)).unwrap();

    // Q0: low lintel slab z=[8..10] inside legacy ±12u snap window must NOT be snapped onto.
    assert!((region.snap_to_local_bvh_floor_raw([64.0, 64.0, 0.0]) - 0.0).abs() < 1e-3);
    assert!(!region.has_headroom_at_navmesh_point_raw([64.0, 64.0, 0.0], 46.0));

    // Q1: closed low lintel (bottom z=18, top z=24) must NOT be snapped onto as floor.
    assert!((region.snap_to_local_bvh_floor_raw([192.0, 64.0, 0.0]) - 0.0).abs() < 1e-3);
    assert!(!region.has_headroom_at_navmesh_point_raw([192.0, 64.0, 0.0], 46.0));
    let (ok_q1, _) = region.walk_straight_end_server(
        [132.0, 64.0, SERVER_Z_OFFSET],
        [192.0, 64.0, SERVER_Z_OFFSET],
        46.0,
    );
    assert!(!ok_q1, "walk into closed low lintel must remain blocked");

    // Q2: single-sided downward-facing ceiling at z=20 must block headroom.
    assert!((region.snap_to_local_bvh_floor_raw([64.0, 192.0, 0.0]) - 0.0).abs() < 1e-3);
    assert!(!region.has_headroom_at_navmesh_point_raw([64.0, 192.0, 0.0], 46.0));

    // Q3: single-sided upward-facing ceiling at z=40 (<46u clearance) must block headroom,
    // and vertical wall at x=192 must block straight walk.
    assert!((region.snap_to_local_bvh_floor_raw([160.0, 192.0, 0.0]) - 0.0).abs() < 1e-3);
    assert!(!region.has_headroom_at_navmesh_point_raw([160.0, 192.0, 0.0], 46.0));
    let (ok_wall, end_wall) = region.walk_straight_end_server(
        [136.0, 192.0, SERVER_Z_OFFSET],
        [240.0, 192.0, SERVER_Z_OFFSET],
        46.0,
    );
    assert!(!ok_wall, "vertical wall must remain blocked");
    assert!(end_wall[0] <= 192.0 + 1e-2, "got {}", end_wall[0]);
}

#[test]
fn headroom_and_walk_handle_bowed_floor_and_reject_low_ceilings() {
    // NavMesh plane sits at z=0 across [0..256]^2; BVH exercises 4 quadrants:
    // - Q0 [0..128, 0..128]: open-sky bowed floor at z=+20 (no floor below; normal.z=+1)
    // - Q1 [128..256, 0..128]: ground at z=0 + closed low lintel slab z=[18..24]
    // - Q2 [0..128, 128..256]: ground at z=0 + downward-facing ceiling at z=20 (normal.z=-1)
    // - Q3 [128..256, 128..256]: ground at z=0 + single-sided upward ceiling at z=40 (<46u)
    let origin_min = [0.0f32, 0.0, -4.0];
    let aabb_max = [256.0f32, 256.0, 128.0];
    let (scale, inv_scale) = BvhData::compute_region_scaling(origin_min, aabb_max);
    let verts = vec![
        // Q0 bowed floor at z=20 (+Z normal)
        [0.0, 0.0, 20.0],
        [128.0, 0.0, 20.0],
        [128.0, 128.0, 20.0],
        [0.0, 128.0, 20.0],
        // Q1 ground at z=0 (+Z normal)
        [128.0, 0.0, 0.0],
        [256.0, 0.0, 0.0],
        [256.0, 128.0, 0.0],
        [128.0, 128.0, 0.0],
        // Q1 closed lintel underside at z=18 (-Z normal)
        [140.0, 16.0, 18.0],
        [244.0, 16.0, 18.0],
        [244.0, 112.0, 18.0],
        [140.0, 112.0, 18.0],
        // Q1 closed lintel top at z=24 (+Z normal)
        [140.0, 16.0, 24.0],
        [244.0, 16.0, 24.0],
        [244.0, 112.0, 24.0],
        [140.0, 112.0, 24.0],
        // Q2 ground at z=0 (+Z normal)
        [0.0, 128.0, 0.0],
        [128.0, 128.0, 0.0],
        [128.0, 256.0, 0.0],
        [0.0, 256.0, 0.0],
        // Q2 downward-facing ceiling at z=20 (-Z normal)
        [16.0, 140.0, 20.0],
        [112.0, 140.0, 20.0],
        [112.0, 244.0, 20.0],
        [16.0, 244.0, 20.0],
        // Q3 ground at z=0 (+Z normal)
        [128.0, 128.0, 0.0],
        [256.0, 128.0, 0.0],
        [256.0, 256.0, 0.0],
        [128.0, 256.0, 0.0],
        // Q3 upward-facing ceiling at z=40 (+Z normal, >28u snap window, <46u clearance)
        [140.0, 140.0, 40.0],
        [244.0, 140.0, 40.0],
        [244.0, 244.0, 40.0],
        [140.0, 244.0, 40.0],
    ];
    let indices = vec![
        // Q0 bowed floor (+Z)
        [0, 1, 2], [0, 2, 3],
        // Q1 ground (+Z)
        [4, 5, 6], [4, 6, 7],
        // Q1 lintel bottom (-Z) and top (+Z)
        [8, 10, 9], [8, 11, 10],
        [12, 13, 14], [12, 14, 15],
        // Q2 ground (+Z) and downward ceiling (-Z)
        [16, 17, 18], [16, 18, 19],
        [20, 22, 21], [20, 23, 22],
        // Q3 ground (+Z) and upward ceiling at z=40 (+Z)
        [24, 25, 26], [24, 26, 27],
        [28, 29, 30], [28, 30, 31],
    ];
    let bvh = BvhData {
        origin_min,
        aabb_max,
        scale,
        inv_scale,
        max_quant_error_ue2: 0.0,
        max_depth: 0,
        nodes: BvhNodes::F32(vec![BvhNodeF32 {
            min: origin_min,
            max: aabb_max,
            first_or_right: 0,
            count: indices.len() as u32,
        }]),
        vertices: BvhVertices::F32(verts),
        indices,
        tri_meta: None,
        raw_vertex_count: 48,
    };
    let nm = NavMeshData {
        rx: 20,
        ry: 18,
        cs: 16,
        ch: 2,
        flags: 0,
        max_climb: 20,
        min_clearance: 46,
        spatial_grid_side: 1,
        vertices: vec![
            NavVertex { x_cell: 0, y_cell: 0, z: 0 },
            NavVertex { x_cell: 16, y_cell: 0, z: 0 },
            NavVertex { x_cell: 16, y_cell: 16, z: 0 },
            NavVertex { x_cell: 0, y_cell: 16, z: 0 },
        ],
        poly_vert_offsets: vec![0, 4],
        poly_verts: vec![0, 1, 2, 3],
        poly_neighbors: vec![NO_POLY_NEIGHBOR; 4],
        poly_meta: vec![PolyMeta {
            surface_tag: SurfaceTag::Walkable.as_u8(),
            flags: 0,
            band_id: 0,
        }],
        portals: Vec::new(),
        spatial_offsets: vec![0, 1],
        spatial_polys: vec![0],
        band_count: 1,
        max_layers_observed: 1,
        max_raw_layers_in_section: 1,
        layers_dropped: 0,
        neighbor_links: 0,
        vertical_portals: 0,
        seam_portals: 0,
    };
    let region =
        L2g2Region::from_bytes(&encode_runtime_pack(&bvh, Some(&nm), ZFrame::RawUe2)).unwrap();

    // Q0: bowed open-sky floor (+20u above NavMesh plane) snaps cleanly and is walkable.
    assert!((region.snap_to_local_bvh_floor_raw([64.0, 64.0, 0.0]) - 20.0).abs() < 1e-3);
    assert!(region.has_headroom_at_navmesh_point_raw([64.0, 64.0, 0.0], 46.0));
    let (ok, _) = region.walk_straight_end_server(
        [16.0, 64.0, SERVER_Z_OFFSET],
        [112.0, 64.0, SERVER_Z_OFFSET],
        46.0,
    );
    assert!(ok, "walk across +20u bowed open-sky floor must succeed");

    // Q1: closed low lintel (bottom z=18, top z=24) must NOT be snapped onto as floor.
    assert!((region.snap_to_local_bvh_floor_raw([192.0, 64.0, 0.0]) - 0.0).abs() < 1e-3);
    assert!(!region.has_headroom_at_navmesh_point_raw([192.0, 64.0, 0.0], 46.0));
    let (ok_q1, _) = region.walk_straight_end_server(
        [132.0, 64.0, SERVER_Z_OFFSET],
        [192.0, 64.0, SERVER_Z_OFFSET],
        46.0,
    );
    assert!(!ok_q1, "walk into closed low lintel must remain blocked");

    // Q2: single-sided downward-facing ceiling at z=20 must block headroom.
    assert!((region.snap_to_local_bvh_floor_raw([64.0, 192.0, 0.0]) - 0.0).abs() < 1e-3);
    assert!(!region.has_headroom_at_navmesh_point_raw([64.0, 192.0, 0.0], 46.0));

    // Q3: single-sided upward-facing ceiling at z=40 (<46u clearance) must block headroom.
    assert!((region.snap_to_local_bvh_floor_raw([192.0, 192.0, 0.0]) - 0.0).abs() < 1e-3);
    assert!(!region.has_headroom_at_navmesh_point_raw([192.0, 192.0, 0.0], 46.0));
}

#[test]
fn walk_straight_follows_humped_bowed_ramp_and_blocks_vertical_wall() {
    // NavMesh sits flat at z=0 across [0..256]x[0..256].
    // - Lower lane y=[0..128]: humped open-sky ramp rising smoothly to z=+44 at x=128
    //   (no floor underneath, >28u snap cap, bows above a straight chord from x=16 to x=240).
    // - Upper lane y=[128..256]: flat floor at z=0 with a vertical wall/counter at x=128 (z=0..80).
    let origin_min = [0.0f32, 0.0, -4.0];
    let aabb_max = [256.0f32, 256.0, 128.0];
    let (scale, inv_scale) = BvhData::compute_region_scaling(origin_min, aabb_max);
    let verts = vec![
        // Lower lane left slope: (0,0,0) -> (128,0,44)
        [0.0, 0.0, 0.0],
        [128.0, 0.0, 44.0],
        [128.0, 128.0, 44.0],
        [0.0, 128.0, 0.0],
        // Lower lane right slope: (128,0,44) -> (256,0,0)
        [128.0, 0.0, 44.0],
        [256.0, 0.0, 0.0],
        [256.0, 128.0, 0.0],
        [128.0, 128.0, 44.0],
        // Upper lane flat floor at z=0
        [0.0, 128.0, 0.0],
        [256.0, 128.0, 0.0],
        [256.0, 256.0, 0.0],
        [0.0, 256.0, 0.0],
        // Upper lane vertical wall/counter at x=128, z=[0..80]
        [128.0, 128.0, 0.0],
        [128.0, 256.0, 0.0],
        [128.0, 256.0, 80.0],
        [128.0, 128.0, 80.0],
    ];
    let indices = vec![
        [0, 1, 2], [0, 2, 3],
        [4, 5, 6], [4, 6, 7],
        [8, 9, 10], [8, 10, 11],
        [12, 13, 14], [12, 14, 15],
    ];
    let bvh = BvhData {
        origin_min,
        aabb_max,
        scale,
        inv_scale,
        max_quant_error_ue2: 0.0,
        max_depth: 0,
        nodes: BvhNodes::F32(vec![BvhNodeF32 {
            min: origin_min,
            max: aabb_max,
            first_or_right: 0,
            count: indices.len() as u32,
        }]),
        vertices: BvhVertices::F32(verts),
        indices,
        tri_meta: None,
        raw_vertex_count: 24,
    };
    let nm = NavMeshData {
        rx: 20,
        ry: 18,
        cs: 16,
        ch: 2,
        flags: 0,
        max_climb: 20,
        min_clearance: 46,
        spatial_grid_side: 1,
        vertices: vec![
            NavVertex { x_cell: 0, y_cell: 0, z: 0 },
            NavVertex { x_cell: 16, y_cell: 0, z: 0 },
            NavVertex { x_cell: 16, y_cell: 16, z: 0 },
            NavVertex { x_cell: 0, y_cell: 16, z: 0 },
        ],
        poly_vert_offsets: vec![0, 4],
        poly_verts: vec![0, 1, 2, 3],
        poly_neighbors: vec![NO_POLY_NEIGHBOR; 4],
        poly_meta: vec![PolyMeta {
            surface_tag: SurfaceTag::Ramp.as_u8(),
            flags: 0,
            band_id: 0,
        }],
        portals: Vec::new(),
        spatial_offsets: vec![0, 1],
        spatial_polys: vec![0],
        band_count: 1,
        max_layers_observed: 1,
        max_raw_layers_in_section: 1,
        layers_dropped: 0,
        neighbor_links: 0,
        vertical_portals: 0,
        seam_portals: 0,
    };
    let region =
        L2g2Region::from_bytes(&encode_runtime_pack(&bvh, Some(&nm), ZFrame::RawUe2)).unwrap();

    // Bowed +44u crest has headroom despite exceeding ±28u snap_to_local_bvh_floor_raw cap.
    assert!((region.snap_to_local_bvh_floor_raw([128.0, 64.0, 0.0]) - 0.0).abs() < 1e-3);
    assert!(region.has_headroom_at_navmesh_point_raw([128.0, 64.0, 0.0], 46.0));
    let (ok_hump, end_hump) = region.walk_straight_end_server(
        [16.0, 64.0, SERVER_Z_OFFSET],
        [240.0, 64.0, SERVER_Z_OFFSET],
        46.0,
    );
    assert!(ok_hump, "ground-following walk must clear +44u ramp hump");
    assert!((end_hump[0] - 240.0).abs() < 1e-2);

    // Vertical wall/counter at x=128 stays strictly blocked and stops before the wall.
    let (ok_wall, end_wall) = region.walk_straight_end_server(
        [16.0, 192.0, SERVER_Z_OFFSET],
        [240.0, 192.0, SERVER_Z_OFFSET],
        46.0,
    );
    assert!(!ok_wall, "vertical wall/counter must remain blocked");
    assert!(
        end_wall[0] <= 128.0 + 1e-2,
        "must stop before wall at x=128, got {}",
        end_wall[0]
    );
}

#[test]
fn zxc_poly_5614_exits_all_8_directions_on_real_17_25_l2g2() {
    let Some(path) = std::env::var_os("L2G2_TEST_17_25_PATH") else {
        eprintln!("skipping zxc_poly_5614_exits_all_8_directions_on_real_17_25_l2g2 (L2G2_TEST_17_25_PATH unset)");
        return;
    };
    let region = L2g2Region::from_file(&path).expect("load real 17_25.l2g2");
    assert!(region.has_source_kind(), "17_25.l2g2 must carry RNM1 source_kind");

    let x = -88_839.0_f32;
    let y = 240_956.0_f32;
    let z = -3_581.0_f32;

    let (fz, tag) = region
        .floor_z_raw(x, y, z, 64.0)
        .expect("floor_z_raw at zxc");
    assert_eq!(tag, SurfaceTag::Walkable, "poly #5614 interior must not be DetachedFlat");
    assert!((fz - (-3580.861)).abs() < 1.0, "unexpected floor z={fz}");

    match region.safe_dismount_landing_raw([x, y, z], 46.0, 0.0) {
        DismountOutcome::Allow { z: lz, tag: ltag } => {
            assert_eq!(ltag, SurfaceTag::Walkable);
            assert!((lz - fz).abs() < 1.0);
        }
        other => panic!("expected Allow on poly #5614 interior, got {other:?}"),
    }

    let rec = region
        .recover_off_mesh_raw([x, y, z], 46.0, |_, _| true)
        .expect("tier 0 recovery at (-88839, 240956, -3581)");
    if region.has_detail_mesh() {
        assert_eq!(
            Some(rec.poly_id),
            region.find_poly_containing_xy_near_z_raw([x, y, z], 20.0),
            "RDM1 pack must match recovery poly strictly via detail Z"
        );
        let dz = region
            .poly_detail_z_at_xy(rec.poly_id, x, y)
            .expect("poly_detail_z_at_xy");
        assert!((dz - fz).abs() < 0.5, "RDM1 detail z={dz} drifted from floor z={fz}");
    } else {
        assert_eq!(rec.poly_id, 5614);
    }
    assert_eq!(rec.tier, 0);
    assert_eq!(rec.tag, SurfaceTag::Walkable);
    assert!((rec.pos[2] - fz).abs() < 1.0);

    // Real RWV1 water surface-band check when region carries water volumes.
    if let Some(wv) = region.water_volumes()
        && let Some(vol) = wv.volumes.first()
    {
        let wx = 0.5 * (vol.min[0] + vol.max[0]);
        let wy = 0.5 * (vol.min[1] + vol.max[1]);
        let wz_mid = 0.5 * (vol.min[2] + vol.max[2]);
        if let Some((bot, top)) = wv.water_volume_at(wx, wy, wz_mid) {
            assert_eq!(wv.water_volume_at(wx, wy, top + 1.0), None);
            assert_eq!(
                wv.water_volume_at_with_band(wx, wy, top + l2g2_core::WATER_SURFACE_BAND_Z, l2g2_core::WATER_SURFACE_BAND_Z),
                Some((bot, top))
            );
            assert_eq!(
                wv.water_volume_at_with_band(wx, wy, top + l2g2_core::WATER_SURFACE_BAND_Z + 1.0, l2g2_core::WATER_SURFACE_BAND_Z),
                None
            );
        }
    }

    // Also verify all 8 exit directions (cardinal + diagonal) succeed cleanly.
    let dist = 128.0_f32;
    let diag = dist * std::f32::consts::FRAC_1_SQRT_2;
    let dirs = [
        (dist, 0.0),
        (-dist, 0.0),
        (0.0, dist),
        (0.0, -dist),
        (diag, diag),
        (diag, -diag),
        (-diag, diag),
        (-diag, -diag),
    ];
    let mut passed = 0usize;
    for (dx, dy) in dirs {
        let (ok, end) = region.walk_straight_end_raw([x, y, z], [x + dx, y + dy, z], 46.0);
        assert!(ok, "zxc must exit dir ({dx:.1}, {dy:.1}), stopped at {end:?}");
        passed += 1;
    }
    assert_eq!(passed, 8);

    // 0-alloc QueryScratch repeated queries on real 17_25.l2g2 starting at poly #5614.
    let nm = region.navmesh().expect("navmesh");
    let to = [x + 512.0, y + 512.0, z];
    let baseline = region
        .find_path_detailed_raw([x, y, z], to, 46.0, 16_384)
        .expect("baseline path on 17_25.l2g2");
    let mut scratch = l2g2_core::QueryScratch::with_poly_capacity(nm.poly_count());
    let warm = region
        .find_path_with_scratch_raw([x, y, z], to, 46.0, 16_384, &mut scratch, |_, _| true)
        .expect("scratch warm path");
    assert_eq!(scratch.poly_path(), baseline.poly_path.as_slice());
    assert!((warm.raw_poly_len - baseline.raw_poly_len).abs() < 1e-3);
    if region.has_detail_mesh() {
        // find_path_detailed_raw drapes waypoints onto RDM1 while 0-alloc scratch omits draping.
        assert!(warm.smoothed_len <= baseline.smoothed_len + 1e-2);
    } else {
        assert!((warm.smoothed_len - baseline.smoothed_len).abs() < 1e-3);
    }
    let bytes_before = scratch.buffer_bytes();
    let wp_ptr_before = scratch.waypoints().as_ptr();
    let pp_ptr_before = scratch.poly_path().as_ptr();
    for _ in 0..1_000 {
        let s = region
            .find_path_with_scratch_raw([x, y, z], to, 46.0, 16_384, &mut scratch, |_, _| true)
            .expect("hot loop path");
        assert!((s.smoothed_len - warm.smoothed_len).abs() < 1e-3);
    }
    assert_eq!(scratch.buffer_bytes(), bytes_before, "QueryScratch grew during hot loop");
    assert_eq!(scratch.waypoints().as_ptr(), wp_ptr_before, "waypoints buffer reallocated");
    assert_eq!(scratch.poly_path().as_ptr(), pp_ptr_before, "poly_path buffer reallocated");
}

#[test]
fn bowed_terrain_fallback_blocks_negative_controls_and_keeps_step_strict() {
    // Region covers [0..512, 0..256]:
    // - Q0 [0..128, 0..128]: sole-upward bowed Terrain/Walkable at z=+31 (poly z=0) -> ALLOWED
    // - Q1 [128..256, 0..128]: single-sided upper deck at z=+35 ABOVE lower ground BVH z=0 (poly z=0) -> BLOCKED
    // - Q2 [256..384, 0..128]: steep cliff slope (normal.z < 0.70) with no lower BVH -> BLOCKED
    // - Q3 [384..512, 0..128]: bowed Terrain/Walkable at z=+31 with a closed vertical door slab at x=448 -> BLOCKED
    // - Step test [0..128, 128..256] (poly z=0, BVH z=0) -> neighbor [128..256, 128..256] (poly z=35, BVH z=35) -> i>0 BLOCKED
    let origin_min = [0.0f32, 0.0, -4.0];
    let aabb_max = [512.0f32, 256.0, 128.0];
    let (scale, inv_scale) = BvhData::compute_region_scaling(origin_min, aabb_max);
    let verts = vec![
        // Q0 sole-upward bowed terrain z=31
        [0.0, 0.0, 31.0],
        [128.0, 0.0, 31.0],
        [128.0, 128.0, 31.0],
        [0.0, 128.0, 31.0],
        // Q1 lower ground z=0 + single-sided upper deck z=35 (+Z only)
        [128.0, 0.0, 0.0],
        [256.0, 0.0, 0.0],
        [256.0, 128.0, 0.0],
        [128.0, 128.0, 0.0],
        [128.0, 0.0, 35.0],
        [256.0, 0.0, 35.0],
        [256.0, 128.0, 35.0],
        [128.0, 128.0, 35.0],
        // Q2 steep cliff (x=256..384, dz=200 over dx=128 -> normal.z ~ 0.54 < 0.70)
        [256.0, 0.0, -69.0],
        [384.0, 0.0, 131.0],
        [384.0, 128.0, 131.0],
        [256.0, 128.0, -69.0],
        // Q3 bowed terrain z=31 + closed door vertical slab at x=448 (z=31..110)
        [384.0, 0.0, 31.0],
        [512.0, 0.0, 31.0],
        [512.0, 128.0, 31.0],
        [384.0, 128.0, 31.0],
        [448.0, 0.0, 31.0],
        [448.0, 128.0, 31.0],
        [448.0, 128.0, 110.0],
        [448.0, 0.0, 110.0],
        // Step lane lower [0..128, 128..256] z=0, upper [128..256, 128..256] z=35
        [0.0, 128.0, 0.0],
        [128.0, 128.0, 0.0],
        [128.0, 256.0, 0.0],
        [0.0, 256.0, 0.0],
        [128.0, 128.0, 35.0],
        [256.0, 128.0, 35.0],
        [256.0, 256.0, 35.0],
        [128.0, 256.0, 35.0],
    ];
    let indices = vec![
        [0, 1, 2], [0, 2, 3],
        [4, 5, 6], [4, 6, 7],
        [8, 9, 10], [8, 10, 11],
        [12, 13, 14], [12, 14, 15],
        [16, 17, 18], [16, 18, 19],
        [20, 21, 22], [20, 22, 23],
        [24, 25, 26], [24, 26, 27],
        [28, 29, 30], [28, 30, 31],
    ];
    let bvh = BvhData {
        origin_min,
        aabb_max,
        scale,
        inv_scale,
        max_quant_error_ue2: 0.0,
        max_depth: 0,
        nodes: BvhNodes::F32(vec![BvhNodeF32 {
            min: [0.0, 0.0, -70.0],
            max: [512.0, 256.0, 135.0],
            first_or_right: 0,
            count: indices.len() as u32,
        }]),
        vertices: BvhVertices::F32(verts),
        indices,
        tri_meta: None,
        raw_vertex_count: 48,
    };
    let mut terrain_meta = PolyMeta {
        surface_tag: SurfaceTag::Walkable as u8,
        flags: 0,
        band_id: 0,
    };
    terrain_meta.set_source_kind(PolySourceKind::Terrain);
    let nm = NavMeshData {
        rx: 20,
        ry: 18,
        cs: 8,
        ch: 2,
        flags: RNM1_FLAG_HAS_SOURCE_KIND,
        max_climb: 20,
        min_clearance: 46,
        spatial_grid_side: 1,
        vertices: vec![
            // Poly 0: [0..512, 0..128] at z=0
            NavVertex { x_cell: 0, y_cell: 0, z: 0 },
            NavVertex { x_cell: 64, y_cell: 0, z: 0 },
            NavVertex { x_cell: 64, y_cell: 16, z: 0 },
            NavVertex { x_cell: 0, y_cell: 16, z: 0 },
            // Poly 1: [0..128, 128..256] at z=0
            NavVertex { x_cell: 0, y_cell: 16, z: 0 },
            NavVertex { x_cell: 16, y_cell: 16, z: 0 },
            NavVertex { x_cell: 16, y_cell: 32, z: 0 },
            NavVertex { x_cell: 0, y_cell: 32, z: 0 },
            // Poly 2: [128..256, 128..256] at z=35 (> 28u step)
            NavVertex { x_cell: 16, y_cell: 16, z: 35 },
            NavVertex { x_cell: 32, y_cell: 16, z: 35 },
            NavVertex { x_cell: 32, y_cell: 32, z: 35 },
            NavVertex { x_cell: 16, y_cell: 32, z: 35 },
        ],
        poly_vert_offsets: vec![0, 4, 8, 12],
        poly_verts: vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
        poly_neighbors: vec![NO_POLY_NEIGHBOR; 12],
        poly_meta: vec![terrain_meta, terrain_meta, terrain_meta],
        portals: Vec::new(),
        spatial_offsets: vec![0, 3],
        spatial_polys: vec![0, 1, 2],
        band_count: 1,
        max_layers_observed: 1,
        max_raw_layers_in_section: 1,
        layers_dropped: 0,
        neighbor_links: 0,
        vertical_portals: 0,
        seam_portals: 0,
    };
    let region =
        L2g2Region::from_bytes(&encode_runtime_pack(&bvh, Some(&nm), ZFrame::RawUe2)).unwrap();

    // Q0: sole-upward bowed Terrain/Walkable accepted cleanly.
    let (fz0, tag0) = region.floor_z_raw(64.0, 64.0, 31.0, 16.0).unwrap();
    assert_eq!(tag0, SurfaceTag::Walkable);
    assert!((fz0 - 31.0).abs() < 0.5);
    assert!(matches!(
        region.safe_dismount_landing_raw([64.0, 64.0, 35.0], 46.0, 0.0),
        DismountOutcome::Allow { tag: SurfaceTag::Walkable, .. }
    ));
    assert!(region.walk_straight_end_raw([64.0, 64.0, 31.0], [112.0, 64.0, 31.0], 46.0).0);

    // Q1: single-sided upper deck at z=35 above lower ground BVH z=0 stays DetachedFlat & blocked.
    let (fz1, tag1) = region.floor_z_raw(192.0, 64.0, 35.0, 16.0).unwrap();
    assert_eq!(tag1, SurfaceTag::DetachedFlat, "upper deck above ground must stay DetachedFlat");
    assert!((fz1 - 35.0).abs() < 0.5);
    assert_eq!(
        region.safe_dismount_landing_raw([192.0, 64.0, 40.0], 46.0, 0.0),
        DismountOutcome::Deny
    );
    assert!(
        !region.walk_straight_end_raw([192.0, 64.0, 35.0], [240.0, 64.0, 35.0], 46.0).0,
        "must not start walking on single-sided upper deck above lower ground"
    );

    // Q2: steep cliff (normal.z ~ 0.54 < 0.70) at x=320 (z=31) stays DetachedFlat & blocked.
    let (_, tag2) = region.floor_z_raw(320.0, 64.0, 40.0, 16.0).unwrap();
    assert_eq!(tag2, SurfaceTag::DetachedFlat, "steep cliff must stay DetachedFlat");
    assert_eq!(
        region.safe_dismount_landing_raw([320.0, 64.0, 50.0], 46.0, 0.0),
        DismountOutcome::Deny
    );
    assert!(
        !region.walk_straight_end_raw([320.0, 64.0, 31.0], [360.0, 64.0, 31.0], 46.0).0,
        "must not walk from steep cliff"
    );

    // Q3: closed door vertical slab at x=448 blocks straight walk across bowed terrain.
    let (ok_door, end_door) =
        region.walk_straight_end_raw([416.0, 64.0, 31.0], [496.0, 64.0, 31.0], 46.0);
    assert!(!ok_door, "closed door must block walk");
    assert!(end_door[0] <= 448.0 + 1e-2, "must stop before door, got {end_door:?}");

    // Step test: i > 0 remains strict at max_step_dz (28u); 35u step from poly 1 to poly 2 fails.
    assert!(
        !region.walk_straight_end_raw([64.0, 192.0, 0.0], [192.0, 192.0, 0.0], 46.0).0,
        "i > 0 must remain strict at 28u"
    );

    // Legacy untagged RNM1 (flags == 0) must NOT enable bowed-terrain fallback.
    let mut legacy_nm = nm.clone();
    legacy_nm.flags = 0;
    let legacy_region =
        L2g2Region::from_bytes(&encode_runtime_pack(&bvh, Some(&legacy_nm), ZFrame::RawUe2))
            .unwrap();
    let (_, legacy_tag) = legacy_region.floor_z_raw(64.0, 64.0, 31.0, 16.0).unwrap();
    assert_eq!(legacy_tag, SurfaceTag::DetachedFlat);
    assert!(
        !legacy_region
            .walk_straight_end_raw([64.0, 64.0, 31.0], [112.0, 64.0, 31.0], 46.0)
            .0
    );
}

#[test]
fn find_nearest_poly_vertical_cap_closest_point_and_off_mesh_recovery() {
    // 2x1 spatial grid covering [0..2048, 0..1024]:
    // - poly 0: huge [0..1024, 0..1024] at z=0 (duplicated in both spatial cells for dedup test)
    // - poly 1: small [1040..1072, 496..528] at z=0 (centroid much closer than poly 0's centroid!)
    // - poly 2: upper floor [0..1024, 0..1024] at z=80 (> DEFAULT_NEAREST_POLY_HALF_Z = 64)
    let nm = NavMeshData {
        rx: 20,
        ry: 18,
        cs: 16,
        ch: 2,
        flags: 0,
        max_climb: 20,
        min_clearance: 46,
        spatial_grid_side: 2,
        vertices: vec![
            // poly 0: [0..1024, 0..1024] z=0
            NavVertex { x_cell: 0, y_cell: 0, z: 0 },
            NavVertex { x_cell: 64, y_cell: 0, z: 0 },
            NavVertex { x_cell: 64, y_cell: 64, z: 0 },
            NavVertex { x_cell: 0, y_cell: 64, z: 0 },
            // poly 1: [1040..1072, 496..528] z=0
            NavVertex { x_cell: 65, y_cell: 31, z: 0 },
            NavVertex { x_cell: 67, y_cell: 31, z: 0 },
            NavVertex { x_cell: 67, y_cell: 33, z: 0 },
            NavVertex { x_cell: 65, y_cell: 33, z: 0 },
            // poly 2: [0..1024, 0..1024] z=80
            NavVertex { x_cell: 0, y_cell: 0, z: 80 },
            NavVertex { x_cell: 64, y_cell: 0, z: 80 },
            NavVertex { x_cell: 64, y_cell: 64, z: 80 },
            NavVertex { x_cell: 0, y_cell: 64, z: 80 },
        ],
        poly_vert_offsets: vec![0, 4, 8, 12],
        poly_verts: vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
        poly_neighbors: vec![NO_POLY_NEIGHBOR; 12],
        poly_meta: vec![
            PolyMeta { surface_tag: SurfaceTag::Walkable as u8, flags: 0, band_id: 0 },
            PolyMeta { surface_tag: SurfaceTag::Walkable as u8, flags: 0, band_id: 0 },
            PolyMeta { surface_tag: SurfaceTag::Walkable as u8, flags: 0, band_id: 1 },
        ],
        // Put poly 0 twice in cell (0,0) to verify dedup.
        portals: Vec::new(),
        spatial_offsets: vec![0, 4, 4, 4, 4],
        spatial_polys: vec![0, 0, 1, 2],
        band_count: 2,
        max_layers_observed: 2,
        max_raw_layers_in_section: 2,
        layers_dropped: 0,
        neighbor_links: 0,
        vertical_portals: 0,
        seam_portals: 0,
    };

    // Vertical Z cap: inside poly 0 & 2 at z=25 -> picks 0; with half_z=20 -> None.
    assert_eq!(nm.find_nearest_poly_bounded([512.0, 512.0, 25.0], 64.0, 64.0).map(|p| p.0), Some(0));
    assert_eq!(nm.find_nearest_poly_bounded([512.0, 512.0, 25.0], 64.0, 20.0), None);
    assert_eq!(nm.find_nearest_poly_bounded([512.0, 512.0, 80.0], 64.0, 64.0).map(|p| p.0), Some(2));
    assert_eq!(nm.find_nearest_poly([512.0, 512.0, 250.0], 512.0), None);

    // Closest-point scoring: x=1030 is 6u from huge poly 0 (centroid 512 away) and 10u from tiny poly 1.
    assert_eq!(nm.find_nearest_poly([1030.0, 512.0, 0.0], 64.0), Some(0));

    // Dedup check: allow_poly sees poly 0 strictly once despite duplicate spatial_polys entry.
    let mut seen_0 = 0usize;
    let _ = nm.find_nearest_poly_bounded_with_filter([512.0, 512.0, 0.0], 64.0, 64.0, |pid, _, _| {
        if pid == 0 {
            seen_0 += 1;
        }
        false
    });
    assert_eq!(seen_0, 1, "fixed [u32; 32] dedup must suppress duplicate spatial entry");

    // Off-mesh recovery refuses static BVH wall and closed dynamic door blink.
    let origin_min = [0.0f32, 0.0, -4.0];
    let aabb_max = [1200.0f32, 1200.0, 160.0];
    let (scale, inv_scale) = BvhData::compute_region_scaling(origin_min, aabb_max);
    let bvh = BvhData {
        origin_min,
        aabb_max,
        scale,
        inv_scale,
        max_quant_error_ue2: 0.0,
        max_depth: 0,
        nodes: BvhNodes::F32(vec![BvhNodeF32 {
            min: origin_min,
            max: aabb_max,
            first_or_right: 0,
            count: 4,
        }]),
        vertices: BvhVertices::F32(vec![
            [0.0, 0.0, 0.0],
            [1200.0, 0.0, 0.0],
            [1200.0, 1200.0, 0.0],
            [0.0, 1200.0, 0.0],
            // Vertical wall blocking x=1028 for y=[0..300], z=[0..100]
            [1028.0, 0.0, 0.0],
            [1028.0, 300.0, 0.0],
            [1028.0, 300.0, 100.0],
            [1028.0, 0.0, 100.0],
        ]),
        indices: vec![[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7]],
        tri_meta: None,
        raw_vertex_count: 12,
    };
    let region =
        L2g2Region::from_bytes(&encode_runtime_pack(&bvh, Some(&nm), ZFrame::RawUe2)).unwrap();

    // Open gap at y=512 (no wall): T0 succeeds (`1030` is 6u from poly 0 edge).
    let rec_open = region
        .recover_off_mesh_raw([1030.0, 512.0, 0.0], 46.0, |_, _| true)
        .expect("open off-mesh recovery");
    assert_eq!(rec_open.poly_id, 0);
    assert_eq!(rec_open.tier, 0);
    assert!(rec_open.pos[0] <= 1024.0);

    // Closed door predicate blocks recovery (zero blink through closed door).
    assert!(
        region
            .recover_off_mesh_raw([1030.0, 512.0, 0.0], 46.0, |_, _| false)
            .is_none(),
        "closed-door predicate must block off-mesh recovery"
    );

    // Static BVH wall at x=1028, y=[0..300] blocks blinking into poly 0 from (1034, 150):
    // recovery must NOT return poly 0 (behind wall), and may only pick poly 1 on the same side (x >= 1040).
    let rec_same_side = region
        .recover_off_mesh_raw([1034.0, 150.0, 0.0], 46.0, |_, _| true)
        .expect("same-side poly 1 reachable at T2 without crossing wall");
    assert_eq!(rec_same_side.poly_id, 1, "must never blink through wall into poly 0");
    assert_eq!(rec_same_side.tier, 2);
    assert!(rec_same_side.pos[0] > 1028.0);

    // When walls at x=1028 and x=1038 seal off x=1034 from poly 0/2 (left) and poly 1 (right),
    // recovery must return None (zero blink through wall).
    let bvh_sealed = BvhData {
        origin_min,
        aabb_max,
        scale,
        inv_scale,
        max_quant_error_ue2: 0.0,
        max_depth: 0,
        nodes: BvhNodes::F32(vec![BvhNodeF32 {
            min: origin_min,
            max: aabb_max,
            first_or_right: 0,
            count: 6,
        }]),
        vertices: BvhVertices::F32(vec![
            [0.0, 0.0, 0.0],
            [1200.0, 0.0, 0.0],
            [1200.0, 1200.0, 0.0],
            [0.0, 1200.0, 0.0],
            [1028.0, 0.0, 0.0],
            [1028.0, 1200.0, 0.0],
            [1028.0, 1200.0, 100.0],
            [1028.0, 0.0, 100.0],
            [1038.0, 0.0, 0.0],
            [1038.0, 1200.0, 0.0],
            [1038.0, 1200.0, 100.0],
            [1038.0, 0.0, 100.0],
        ]),
        indices: vec![
            [0, 1, 2],
            [0, 2, 3],
            [4, 5, 6],
            [4, 6, 7],
            [8, 9, 10],
            [8, 10, 11],
        ],
        tri_meta: None,
        raw_vertex_count: 18,
    };
    let region_sealed =
        L2g2Region::from_bytes(&encode_runtime_pack(&bvh_sealed, Some(&nm), ZFrame::RawUe2))
            .unwrap();
    assert!(
        region_sealed
            .recover_off_mesh_raw([1034.0, 150.0, 0.0], 46.0, |_, _| true)
            .is_none(),
        "must not blink through walls sealing off all walkable polys"
    );

    // Tier 1 recovery: 60u outside edge (y=700, no wall) exceeds T0 (32u) and succeeds at T1 (128u).
    let rec_t1 = region
        .recover_off_mesh_raw([1084.0, 700.0, 0.0], 46.0, |_, _| true)
        .expect("tier 1 recovery");
    assert_eq!(rec_t1.tier, 1);
    assert_eq!(rec_t1.poly_id, 0);
}

#[test]
fn query_scratch_astar_edge_midpoint_cost_and_zero_alloc_hot_loop() {
    // 3-poly strip [0..384]x[0..256] where start/goal are near y=32 of wide polys,
    // exercising shared-edge midpoint distance scoring.
    let nm = NavMeshData {
        rx: 20,
        ry: 18,
        cs: 8,
        ch: 2,
        flags: 0,
        max_climb: 20,
        min_clearance: 46,
        spatial_grid_side: 1,
        vertices: vec![
            // poly 0: [0..128, 0..256]
            NavVertex { x_cell: 0, y_cell: 0, z: 0 },
            NavVertex { x_cell: 16, y_cell: 0, z: 0 },
            NavVertex { x_cell: 16, y_cell: 32, z: 0 },
            NavVertex { x_cell: 0, y_cell: 32, z: 0 },
            // poly 1: [128..256, 0..256]
            NavVertex { x_cell: 16, y_cell: 0, z: 0 },
            NavVertex { x_cell: 32, y_cell: 0, z: 0 },
            NavVertex { x_cell: 32, y_cell: 32, z: 0 },
            NavVertex { x_cell: 16, y_cell: 32, z: 0 },
            // poly 2: [256..384, 0..256]
            NavVertex { x_cell: 32, y_cell: 0, z: 0 },
            NavVertex { x_cell: 48, y_cell: 0, z: 0 },
            NavVertex { x_cell: 48, y_cell: 32, z: 0 },
            NavVertex { x_cell: 32, y_cell: 32, z: 0 },
        ],
        poly_vert_offsets: vec![0, 4, 8, 12],
        poly_verts: vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
        poly_neighbors: vec![
            NO_POLY_NEIGHBOR, 1, NO_POLY_NEIGHBOR, NO_POLY_NEIGHBOR,
            NO_POLY_NEIGHBOR, 2, NO_POLY_NEIGHBOR, 0,
            NO_POLY_NEIGHBOR, NO_POLY_NEIGHBOR, NO_POLY_NEIGHBOR, 1,
        ],
        poly_meta: vec![
            PolyMeta { surface_tag: SurfaceTag::Walkable as u8, flags: 0, band_id: 0 };
            3
        ],
        portals: Vec::new(),
        spatial_offsets: vec![0, 3],
        spatial_polys: vec![0, 1, 2],
        band_count: 1,
        max_layers_observed: 1,
        max_raw_layers_in_section: 1,
        layers_dropped: 0,
        neighbor_links: 4,
        vertical_portals: 0,
        seam_portals: 0,
    };

    let from = [16.0, 32.0, 0.0];
    let to = [368.0, 32.0, 0.0];
    let base = nm.find_path(from, to).expect("baseline path");
    assert_eq!(base.poly_path, vec![0, 1, 2]);
    // Edge midpoints are (128, 128, 0) and (256, 128, 0).
    let expected_raw = ((128.0 - 16.0_f32).hypot(128.0 - 32.0))
        + 128.0
        + ((368.0 - 256.0_f32).hypot(32.0 - 128.0));
    assert!(
        (base.raw_poly_len - expected_raw).abs() < 1e-2,
        "expected edge-midpoint raw_poly_len {expected_raw}, got {}",
        base.raw_poly_len
    );
    assert!((base.smoothed_len - (368.0 - 16.0)).abs() < 1e-2);

    // Static check: hot pathfinding + bounded nearest-poly functions contain no heap-allocating tokens.
    let src = include_str!("../src/navmesh.rs");
    for (start_pat, end_pat) in [
        ("pub fn find_nearest_poly_bounded_with_filter", "pub fn pick_poly_raw("),
        ("pub fn find_path_with_scratch", "pub fn find_path_with_filters"),
        ("pub fn ssfa_pull_into(", "pub fn ssfa_pull("),
    ] {
        let s = src.find(start_pat).expect(start_pat);
        let e = src.find(end_pat).expect(end_pat);
        let body = &src[s..e];
        for forbidden in [
            "Vec::", "vec!", "Box::", "HashMap", "BTreeMap", "HashSet", "String::", "to_vec",
            "to_owned", "format!", "clone(",
        ] {
            assert!(
                !body.contains(forbidden),
                "hot navmesh fn `{start_pat}` must stay 0-alloc, found `{forbidden}`"
            );
        }
    }

    // Buffer pointer & capacity invariance across 1,000 hot-loop calls.
    let mut scratch = l2g2_core::QueryScratch::with_poly_capacity(nm.poly_count());
    let warm = nm
        .find_path_with_scratch(from, to, 1024, &mut scratch, |_| true, |_, _| true)
        .expect("warm scratch");
    assert_eq!(scratch.poly_path(), base.poly_path.as_slice());
    assert!((warm.raw_poly_len - base.raw_poly_len).abs() < 1e-3);
    assert!((warm.smoothed_len - base.smoothed_len).abs() < 1e-3);
    let cap_bytes = scratch.buffer_bytes();
    let wp_ptr = scratch.waypoints().as_ptr();
    let pp_ptr = scratch.poly_path().as_ptr();
    for _ in 0..1_000 {
        let s = nm
            .find_path_with_scratch(from, to, 1024, &mut scratch, |_| true, |_, _| true)
            .expect("loop scratch");
        assert!((s.smoothed_len - base.smoothed_len).abs() < 1e-3);
    }
    assert_eq!(scratch.buffer_bytes(), cap_bytes);
    assert_eq!(scratch.waypoints().as_ptr(), wp_ptr);
    assert_eq!(scratch.poly_path().as_ptr(), pp_ptr);
}

#[test]
fn bvh_has_ceiling_within_exact_boundary_and_underflow_guards() {
    let origin_min = [0.0f32, 0.0, 0.0];
    let aabb_max = [128.0f32, 128.0, 128.0];
    let (scale, inv_scale) = BvhData::compute_region_scaling(origin_min, aabb_max);
    let bvh = BvhData {
        origin_min,
        aabb_max,
        scale,
        inv_scale,
        max_quant_error_ue2: 0.0,
        max_depth: 0,
        nodes: BvhNodes::F32(vec![BvhNodeF32 {
            min: origin_min,
            max: aabb_max,
            first_or_right: 0,
            count: 2,
        }]),
        // Ceiling quad at exact z = 100.0
        vertices: BvhVertices::F32(vec![
            [0.0, 0.0, 100.0],
            [128.0, 0.0, 100.0],
            [128.0, 128.0, 100.0],
            [0.0, 128.0, 100.0],
        ]),
        indices: vec![[0, 1, 2], [0, 2, 3]],
        tri_meta: None,
        raw_vertex_count: 6,
    };

    // Exact boundary at z=100.0 (previously clearance=99.0 overshot to z=101.0 and returned true).
    assert!(!bvh.has_ceiling_within(64.0, 64.0, 0.0, 99.0));
    assert!(!bvh.has_ceiling_within(64.0, 64.0, 0.0, 99.9));
    assert!(bvh.has_ceiling_within(64.0, 64.0, 0.0, 100.0));
    assert!(bvh.has_ceiling_within(64.0, 64.0, 0.0, 100.5));

    // Underflow, negative, zero, and non-finite clearance values safely return false.
    for bad in [2.0, 1.0, 0.0, -5.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert!(
            !bvh.has_ceiling_within(64.0, 64.0, 0.0, bad),
            "clearance={bad} must return false"
        );
    }
}
