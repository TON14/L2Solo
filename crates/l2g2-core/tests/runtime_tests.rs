#![forbid(unsafe_code)]

use std::error::Error;

use l2g2_core::{
    BVH_FLAG_NODE_F32, BVH_FLAG_VERT_F32, BVH_FLAG_VERT_TILE_LOCAL_U16, BvhData, BvhNodeF32,
    BvhNodeU16, BvhNodes, BvhVertexMode, BvhVertices, DismountOutcome, EncodeHeaderParams,
    L2G2_DIR_ENTRY_LEN, L2G2_HEADER_LEN, L2G2_SCHEMA_MAJOR, L2G2_SCHEMA_MINOR,
    L2G2_SECTION_ALIGN, L2g2Error, L2g2Region, MAX_REGION_BYTES, NAVMESH_HEADER_LEN,
    NO_POLY_NEIGHBOR, NavMeshData, NavPortal, NavVertex, PORTAL_FLAG_VERTICAL, PolyMeta,
    REGION_WORLD_SIZE, SEC_FLAG_REQUIRED, SECTION_KIND_METADATA_JSON, SECTION_KIND_NAVMESH,
    SECTION_KIND_SPAN_GRID, SECTION_KIND_STATIC_LOS_BVH, SERVER_Z_OFFSET, SurfaceTag, ZFrame,
    crc32, encode_container, raw_to_server_z, server_to_raw_z,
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

    // Floor Z tags distinguish walkable ground, sloped roof, and detached flat
    let (fz_g, tg_g) = region.floor_z_raw(40.0, 40.0, 10.0, 20.0).unwrap();
    assert!(fz_g.abs() < 1.0 && tg_g == SurfaceTag::Walkable);
    let (fz_r, tg_r) = region.floor_z_raw(112.0, 128.0, 300.0, 50.0).unwrap();
    assert!(fz_r > 120.0 && fz_r < 260.0 && tg_r == SurfaceTag::Roof);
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
