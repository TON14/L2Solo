//! T1 codec, integrity, validation, and legacy compatibility tests for `RDO1` (`0x0007`).

use std::path::Path;

use l2g2_core::{
    BvhData, BvhNodes, BvhVertices, DROP_FLAG_BOT_ALLOWED, DROP_FLAG_WATER_DEEP,
    DROP_FLAG_WATER_SHALLOW, DROP_LINKS_FORMAT_VERSION, DROP_LINKS_HEADER_LEN, DROP_LINKS_MAGIC,
    DROP_RECORD_LEN, DropKind, DropLinksData, DropRecord, EncodeHeaderParams, L2G2_SCHEMA_MAJOR,
    L2G2_SCHEMA_MINOR, L2g2Region, NO_POLY_NEIGHBOR, NavMeshData, NavVertex, PolyMeta,
    REGION_WORLD_SIZE, SECTION_KIND_DROP_LINKS, SECTION_KIND_NAVMESH,
    SECTION_KIND_STATIC_LOS_BVH, SurfaceTag, ZFrame, crc32, encode_container,
};

fn minimal_bvh_payload() -> Vec<u8> {
    let bvh = BvhData {
        origin_min: [-98304.0, 229376.0, -1000.0],
        aabb_max: [-98000.0, 229680.0, 100.0],
        scale: [1.0, 1.0, 1.0],
        inv_scale: [1.0, 1.0, 1.0],
        max_quant_error_ue2: 0.0,
        max_depth: 1,
        nodes: BvhNodes::F32(Vec::new()),
        vertices: BvhVertices::F32(vec![
            [-98304.0, 229376.0, 0.0],
            [-98200.0, 229376.0, 0.0],
            [-98200.0, 229480.0, 0.0],
        ]),
        indices: vec![[0, 1, 2]],
        tri_meta: None,
        raw_vertex_count: 3,
    };
    let mut out = Vec::new();
    bvh.encode_payload(&mut out);
    out
}

/// Builds a small valid `RNM1` mesh on region `(17, 25)` (`cs = 8`, `max_cell = 4096`):
/// - poly `0`: high dry ledge at `z = 0`, `x_cell: 10..20, y_cell: 10..20`
///   - `e[0]` (`y=10`): `WALL`, non-border
///   - `e[1]` (`x=20`): linked to poly `2` (same height, NOT a WALL)
///   - `e[2]` (`y=20`): `WALL`, non-border
///   - `e[3]` (`x=10`): `WALL`, non-border
/// - poly `1`: lower dry landing at `z = -100`, `x_cell: 10..20, y_cell: 30..40`
/// - poly `2`: neighbor at `z = 0`, `x_cell: 20..30, y_cell: 10..20`
/// - poly `3`: border ledge touching `x_cell == 0`, `e[3]` is a BORDER WALL edge
/// - poly `4`: deep `WaterBed` landing at `z = -500`, `x_cell: 10..20, y_cell: 50..60`
fn test_navmesh() -> NavMeshData {
    let vertices = vec![
        // poly 0 (0..4)
        NavVertex { x_cell: 10, y_cell: 10, z: 0 },
        NavVertex { x_cell: 20, y_cell: 10, z: 0 },
        NavVertex { x_cell: 20, y_cell: 20, z: 0 },
        NavVertex { x_cell: 10, y_cell: 20, z: 0 },
        // poly 1 (4..8)
        NavVertex { x_cell: 10, y_cell: 30, z: -100 },
        NavVertex { x_cell: 20, y_cell: 30, z: -100 },
        NavVertex { x_cell: 20, y_cell: 40, z: -100 },
        NavVertex { x_cell: 10, y_cell: 40, z: -100 },
        // poly 2 (8..10) sharing edge (1, 2) with poly 0
        NavVertex { x_cell: 30, y_cell: 10, z: 0 },
        NavVertex { x_cell: 30, y_cell: 20, z: 0 },
        // poly 3 (10..14) touching x_cell == 0 border
        NavVertex { x_cell: 0, y_cell: 10, z: 0 },
        NavVertex { x_cell: 8, y_cell: 10, z: 0 },
        NavVertex { x_cell: 8, y_cell: 20, z: 0 },
        NavVertex { x_cell: 0, y_cell: 20, z: 0 },
        // poly 4 (14..18) WaterBed far below (for DamagingDrop & WaterJump tests)
        NavVertex { x_cell: 10, y_cell: 50, z: -500 },
        NavVertex { x_cell: 20, y_cell: 50, z: -500 },
        NavVertex { x_cell: 20, y_cell: 60, z: -500 },
        NavVertex { x_cell: 10, y_cell: 60, z: -500 },
    ];
    let poly_vert_offsets = vec![0, 4, 8, 12, 16, 20];
    let poly_verts = vec![
        0, 1, 2, 3, // p0
        4, 5, 6, 7, // p1
        1, 8, 9, 2, // p2
        10, 11, 12, 13, // p3
        14, 15, 16, 17, // p4
    ];
    let poly_neighbors = vec![
        NO_POLY_NEIGHBOR, 2, NO_POLY_NEIGHBOR, NO_POLY_NEIGHBOR, // p0: e[1] linked to p2
        NO_POLY_NEIGHBOR, NO_POLY_NEIGHBOR, NO_POLY_NEIGHBOR, NO_POLY_NEIGHBOR, // p1
        NO_POLY_NEIGHBOR, NO_POLY_NEIGHBOR, NO_POLY_NEIGHBOR, 0, // p2: e[3] linked to p0
        NO_POLY_NEIGHBOR, NO_POLY_NEIGHBOR, NO_POLY_NEIGHBOR, NO_POLY_NEIGHBOR, // p3: e[3] is x=0 border
        NO_POLY_NEIGHBOR, NO_POLY_NEIGHBOR, NO_POLY_NEIGHBOR, NO_POLY_NEIGHBOR, // p4: WaterBed
    ];
    let poly_meta = vec![
        PolyMeta { surface_tag: SurfaceTag::Walkable.as_u8(), flags: 0, band_id: 0 },
        PolyMeta { surface_tag: SurfaceTag::Walkable.as_u8(), flags: 0, band_id: 0 },
        PolyMeta { surface_tag: SurfaceTag::Walkable.as_u8(), flags: 0, band_id: 0 },
        PolyMeta { surface_tag: SurfaceTag::Walkable.as_u8(), flags: 0, band_id: 0 },
        PolyMeta { surface_tag: SurfaceTag::WaterBed.as_u8(), flags: 0, band_id: 0 },
    ];
    NavMeshData {
        rx: 17,
        ry: 25,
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
        spatial_offsets: vec![0, 5],
        spatial_polys: vec![0, 1, 2, 3, 4],
        band_count: 1,
        max_layers_observed: 1,
        max_raw_layers_in_section: 1,
        layers_dropped: 0,
        neighbor_links: 2,
        vertical_portals: 0,
        seam_portals: 0,
    }
}

fn header_params() -> EncodeHeaderParams {
    EncodeHeaderParams {
        schema_major: L2G2_SCHEMA_MAJOR,
        schema_minor: L2G2_SCHEMA_MINOR,
        rx: 17,
        ry: 25,
        z_frame: ZFrame::RawUe2,
        cs: 8,
        ch: 2,
        max_slope_deg_x100: 4557,
        min_clearance_u: 46,
        z_origin_raw: -1000,
        z_span_raw: 1100,
    }
}

fn sample_records() -> Vec<DropRecord> {
    vec![
        DropRecord {
            from_poly: 0,
            to_poly: 1,
            from_edge_idx: 2,
            kind: DropKind::SlopeSlide,
            flags: 0,
            entry_t_q16: 32768,
            drop_height_u: 100,
            land_x_cell: 15,
            land_y_cell: 35,
            land_z_raw: -100,
            water_depth_u: 0,
        },
        DropRecord {
            from_poly: 0,
            to_poly: 4,
            from_edge_idx: 2,
            kind: DropKind::WaterJump,
            flags: DROP_FLAG_WATER_DEEP,
            entry_t_q16: 49152,
            drop_height_u: 424,
            land_x_cell: 15,
            land_y_cell: 55,
            land_z_raw: -500,
            water_depth_u: 76,
        },
    ]
}

fn encode_region_with_rdo1(nm: &NavMeshData, drops: &DropLinksData, rdo_flags: u16) -> Vec<u8> {
    let mut nm_payload = Vec::new();
    nm.encode_payload(&mut nm_payload);
    let mut rdo_payload = Vec::new();
    drops.encode_payload(&mut rdo_payload);
    encode_container(
        header_params(),
        &[
            (SECTION_KIND_STATIC_LOS_BVH, 1, minimal_bvh_payload()),
            (SECTION_KIND_NAVMESH, 0, nm_payload),
            (SECTION_KIND_DROP_LINKS, rdo_flags, rdo_payload),
        ],
    )
}

#[test]
fn rdo1_roundtrip_and_csr_lookup() {
    let nm = test_navmesh();
    let mut nm_payload = Vec::new();
    nm.encode_payload(&mut nm_payload);
    let nm_crc = crc32(&nm_payload);

    let recs = sample_records();
    let drops = DropLinksData::new(nm.poly_count() as u32, nm_crc, recs.clone()).expect("new");
    assert_eq!(drops.serialized_bytes(), DROP_LINKS_HEADER_LEN + 2 * DROP_RECORD_LEN);
    assert_eq!(drops.drop_count_by_kind(), [1, 0, 0, 1]);
    assert_eq!(drops.drops_from_poly(0).len(), 2);
    assert!(drops.drops_from_poly(1).is_empty());
    assert!(drops.drops_from_poly(999).is_empty());

    let mut payload = Vec::new();
    drops.try_encode_payload(&mut payload).expect("encode");
    assert_eq!(&payload[0..4], &DROP_LINKS_MAGIC);
    assert_eq!(payload[4], DROP_LINKS_FORMAT_VERSION);

    let dec = DropLinksData::decode_payload(&payload).expect("decode");
    assert_eq!(dec, drops);
    dec.validate_against_rnm1_crc(&nm, nm_crc, None).expect("validate");

    let region_bytes = encode_region_with_rdo1(&nm, &drops, 0);
    let region = L2g2Region::from_bytes(&region_bytes).expect("region decode");
    assert!(region.has_drop_links());
    let loaded = region.drop_links().expect("drop links");
    assert_eq!(loaded.len(), 2);
    assert_eq!(loaded.drops_from_poly(0), recs.as_slice());
    assert!(region.ram_bytes() >= loaded.ram_bytes());

    // WaterBed target is accepted by is_in_walkable_component, rejected by is_in_safe_component.
    assert!(!nm.is_in_safe_component(4, 1));
    assert!(nm.is_in_walkable_component(4, 1));
}

#[test]
fn rdo1_rejects_malformed_headers_and_ordering() {
    let nm = test_navmesh();
    let mut nm_payload = Vec::new();
    nm.encode_payload(&mut nm_payload);
    let nm_crc = crc32(&nm_payload);
    let drops = DropLinksData::new(nm.poly_count() as u32, nm_crc, sample_records()).expect("new");
    let mut good = Vec::new();
    drops.encode_payload(&mut good);

    // Bad magic
    let mut bad = good.clone();
    bad[0] = b'X';
    assert!(DropLinksData::decode_payload(&bad).is_err());

    // Bad format version
    let mut bad = good.clone();
    bad[4] = 2;
    assert!(DropLinksData::decode_payload(&bad).is_err());

    // Unknown header flag
    let mut bad = good.clone();
    bad[5] = 1;
    assert!(DropLinksData::decode_payload(&bad).is_err());

    // Non-zero reserved0
    let mut bad = good.clone();
    bad[6] = 1;
    assert!(DropLinksData::decode_payload(&bad).is_err());

    // Non-zero reserved1
    let mut bad = good.clone();
    bad[20] = 1;
    assert!(DropLinksData::decode_payload(&bad).is_err());

    // Non-zero record reserved byte
    let mut bad = good.clone();
    bad[DROP_LINKS_HEADER_LEN + 11] = 1;
    assert!(DropLinksData::decode_payload(&bad).is_err());

    // Trailing byte / truncated
    let mut bad = good.clone();
    bad.push(0);
    assert!(DropLinksData::decode_payload(&bad).is_err());
    assert!(DropLinksData::decode_payload(&good[..good.len() - 1]).is_err());

    // Unsorted records rejected by both encoder and decoder.
    let mut reversed = sample_records();
    reversed.reverse();
    let unsorted_data = DropLinksData {
        flags: 0,
        rnm1_poly_count: nm.poly_count() as u32,
        rnm1_crc32: nm_crc,
        records: reversed,
        poly_offsets: vec![0; nm.poly_count() + 1],
    };
    let mut enc_buf = Vec::new();
    assert!(unsorted_data.try_encode_payload(&mut enc_buf).is_err());
    unsorted_data.encode_payload(&mut enc_buf);
    assert!(DropLinksData::decode_payload(&enc_buf).is_err());

    // Duplicate keys rejected by both encoder and decoder.
    let dup = sample_records()[0];
    let dup_data = DropLinksData {
        flags: 0,
        rnm1_poly_count: nm.poly_count() as u32,
        rnm1_crc32: nm_crc,
        records: vec![dup, dup],
        poly_offsets: vec![0; nm.poly_count() + 1],
    };
    let mut enc_buf = Vec::new();
    assert!(dup_data.try_encode_payload(&mut enc_buf).is_err());
    dup_data.encode_payload(&mut enc_buf);
    assert!(DropLinksData::decode_payload(&enc_buf).is_err());
}

#[test]
fn rdo1_rejects_semantic_and_cross_section_violations() {
    let nm = test_navmesh();
    let mut nm_payload = Vec::new();
    nm.encode_payload(&mut nm_payload);
    let nm_crc = crc32(&nm_payload);

    let base = DropRecord {
        from_poly: 0,
        to_poly: 1,
        from_edge_idx: 2,
        kind: DropKind::SafeDrop,
        flags: 0,
        entry_t_q16: 32768,
        drop_height_u: 100,
        land_x_cell: 15,
        land_y_cell: 35,
        land_z_raw: -100,
        water_depth_u: 0,
    };

    // CRC mismatch
    let bad_crc = DropLinksData::new(nm.poly_count() as u32, nm_crc ^ 1, vec![base]).unwrap();
    assert!(bad_crc.validate_against_rnm1_crc(&nm, nm_crc, None).is_err());

    // Poly count mismatch
    let bad_pc = DropLinksData::new(nm.poly_count() as u32 + 1, nm_crc, vec![base]).unwrap();
    assert!(bad_pc.validate_against_rnm1_crc(&nm, nm_crc, None).is_err());

    // from_poly == to_poly
    let mut r = base;
    r.to_poly = r.from_poly;
    assert!(DropLinksData::new(nm.poly_count() as u32, nm_crc, vec![r]).is_err());

    // Non-WALL edge (poly 0 e[1] is linked to poly 2)
    let mut r = base;
    r.from_edge_idx = 1;
    let non_wall = DropLinksData::new(nm.poly_count() as u32, nm_crc, vec![r]).unwrap();
    assert!(non_wall.validate_against_rnm1_crc(&nm, nm_crc, None).is_err());

    // Out-of-range from_edge_idx
    let mut r = base;
    r.from_edge_idx = 4;
    let bad_edge = DropLinksData::new(nm.poly_count() as u32, nm_crc, vec![r]).unwrap();
    assert!(bad_edge.validate_against_rnm1_crc(&nm, nm_crc, None).is_err());

    // Border edge (poly 3 e[3] has both verts at x_cell == 0)
    let mut r = base;
    r.from_poly = 3;
    r.from_edge_idx = 3;
    let border = DropLinksData::new(nm.poly_count() as u32, nm_crc, vec![r]).unwrap();
    assert!(border.validate_against_rnm1_crc(&nm, nm_crc, None).is_err());

    // land_cell boundary: 4096 accepted, 4097 rejected (cs = 8 -> max_cell = 4096)
    let max_cell = (REGION_WORLD_SIZE / i32::from(nm.cs)) as u16;
    assert_eq!(max_cell, 4096);
    let mut r = base;
    r.land_x_cell = max_cell;
    r.land_y_cell = max_cell;
    let ok_bound = DropLinksData::new(nm.poly_count() as u32, nm_crc, vec![r]).unwrap();
    assert!(ok_bound.validate_against_rnm1_crc(&nm, nm_crc, None).is_ok());

    let mut r = base;
    r.land_x_cell = max_cell + 1;
    let bad_bound = DropLinksData::new(nm.poly_count() as u32, nm_crc, vec![r]).unwrap();
    assert!(bad_bound.validate_against_rnm1_crc(&nm, nm_crc, None).is_err());

    // drop_height_u <= 20 rejected
    let mut r = base;
    r.drop_height_u = 20;
    assert!(DropLinksData::new(nm.poly_count() as u32, nm_crc, vec![r]).is_err());

    // DamagingDrop <= 333 rejected; 334 accepted
    let mut r = base;
    r.kind = DropKind::DamagingDrop;
    r.drop_height_u = 333;
    assert!(DropLinksData::new(nm.poly_count() as u32, nm_crc, vec![r]).is_err());
    r.drop_height_u = 334;
    assert!(DropLinksData::new(nm.poly_count() as u32, nm_crc, vec![r]).is_ok());

    // WaterJump rules: zero depth, both flags, mismatched deep/shallow, shallow accepted
    let wbase = DropRecord {
        from_poly: 0,
        to_poly: 4,
        from_edge_idx: 2,
        kind: DropKind::WaterJump,
        flags: DROP_FLAG_WATER_DEEP,
        entry_t_q16: 32768,
        drop_height_u: 50,
        land_x_cell: 15,
        land_y_cell: 55,
        land_z_raw: -500,
        water_depth_u: 76,
    };
    let mut r = wbase;
    r.water_depth_u = 0;
    assert!(DropLinksData::new(nm.poly_count() as u32, nm_crc, vec![r]).is_err());

    let mut r = wbase;
    r.flags = DROP_FLAG_WATER_DEEP | DROP_FLAG_WATER_SHALLOW;
    assert!(DropLinksData::new(nm.poly_count() as u32, nm_crc, vec![r]).is_err());

    let mut r = wbase;
    r.flags = 0;
    assert!(DropLinksData::new(nm.poly_count() as u32, nm_crc, vec![r]).is_err());

    let mut r = wbase;
    r.water_depth_u = 48; // <= 48 requires SHALLOW, not DEEP
    assert!(DropLinksData::new(nm.poly_count() as u32, nm_crc, vec![r]).is_err());
    r.flags = DROP_FLAG_WATER_SHALLOW;
    assert!(DropLinksData::new(nm.poly_count() as u32, nm_crc, vec![r]).is_ok());

    // Dry kind with water_depth_u != 0 or water flag rejected
    let mut r = base;
    r.water_depth_u = 10;
    assert!(DropLinksData::new(nm.poly_count() as u32, nm_crc, vec![r]).is_err());
    let mut r = base;
    r.flags = DROP_FLAG_WATER_SHALLOW;
    assert!(DropLinksData::new(nm.poly_count() as u32, nm_crc, vec![r]).is_err());

    // Bot-allowed flag survives roundtrip
    let mut r = base;
    r.flags = DROP_FLAG_BOT_ALLOWED;
    let bot_ok = DropLinksData::new(nm.poly_count() as u32, nm_crc, vec![r]).unwrap();
    assert!(bot_ok.records[0].bot_allowed());

    // land_z_raw outside +-20u of to_poly surface Z rejected
    let mut r = base;
    r.land_z_raw = -121;
    let bad_z = DropLinksData::new(nm.poly_count() as u32, nm_crc, vec![r]).unwrap();
    assert!(bad_z.validate_against_rnm1_crc(&nm, nm_crc, None).is_err());

    // RDO1 without RNM1 fails closed at container decode
    let mut rdo_payload = Vec::new();
    DropLinksData::new(nm.poly_count() as u32, nm_crc, vec![base])
        .unwrap()
        .encode_payload(&mut rdo_payload);
    let no_nm = encode_container(
        header_params(),
        &[
            (SECTION_KIND_STATIC_LOS_BVH, 1, minimal_bvh_payload()),
            (SECTION_KIND_DROP_LINKS, 0, rdo_payload),
        ],
    );
    assert!(L2g2Region::from_bytes(&no_nm).is_err());
}

#[test]
fn legacy_container_without_rdo1_decodes_cleanly() {
    // Build a legacy-style container omitting optional 0x0007 RDO1.
    let nm = test_navmesh();
    let mut nm_payload = Vec::new();
    nm.encode_payload(&mut nm_payload);
    let legacy_bytes = encode_container(
        header_params(),
        &[
            (SECTION_KIND_STATIC_LOS_BVH, 1, minimal_bvh_payload()),
            (SECTION_KIND_NAVMESH, 0, nm_payload),
        ],
    );
    let reg = L2g2Region::from_bytes(&legacy_bytes).expect("legacy decode");
    assert!(!reg.has_drop_links());
    assert!(reg.drop_links().is_none());

    // Also verify the real pilot-v5 fixture when provided via env var.
    if let Some(path) = std::env::var_os("L2G2_LEGACY_FIXTURE") {
        let p = Path::new(&path);
        if p.is_file() {
            let reg = L2g2Region::from_file(p).expect("legacy fixture decode");
            assert!(!reg.has_drop_links());
            assert!(reg.drop_links().is_none());
        }
    }
}
