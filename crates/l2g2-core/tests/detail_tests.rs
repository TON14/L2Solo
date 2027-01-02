#![forbid(unsafe_code)]

use l2g2_core::{
    BvhData, BvhNodeF32, BvhNodes, BvhVertices, DETAIL_DEFAULT_DRAPE_EPS_U,
    DETAIL_DESC_FLAG_EXACT_F32, DETAIL_DESC_FLAG_U16_INDICES, DismountOutcome,
    EncodeHeaderParams, L2G2_DIR_ENTRY_LEN, L2G2_HEADER_LEN, L2G2_SCHEMA_MAJOR,
    L2G2_SCHEMA_MINOR, L2g2Region, NAVMESH_DETAIL_HEADER_LEN, NO_POLY_NEIGHBOR, NavMeshData,
    NavMeshDetail, NavMeshDetailBuilder, NavVertex, PolyDetailInput, PolyMeta, PolySourceKind,
    RNM1_FLAG_HAS_SOURCE_KIND, SEC_FLAG_REQUIRED, SECTION_KIND_NAVMESH,
    SECTION_KIND_NAVMESH_DETAIL, SECTION_KIND_STATIC_LOS_BVH, SERVER_Z_OFFSET, SurfaceTag, ZFrame,
    crc32, encode_container,
};

fn header_params() -> EncodeHeaderParams {
    EncodeHeaderParams {
        schema_major: L2G2_SCHEMA_MAJOR,
        schema_minor: L2G2_SCHEMA_MINOR,
        rx: 20,
        ry: 18,
        z_frame: ZFrame::RawUe2,
        cs: 8,
        ch: 2,
        max_slope_deg_x100: 4557,
        min_clearance_u: 46,
        z_origin_raw: -1000,
        z_span_raw: 2000,
    }
}

fn flat_bvh(min: [f32; 3], max: [f32; 3], verts: Vec<[f32; 3]>, indices: Vec<[u32; 3]>) -> BvhData {
    let (scale, inv_scale) = BvhData::compute_region_scaling(min, max);
    BvhData {
        origin_min: min,
        aabb_max: max,
        scale,
        inv_scale,
        max_quant_error_ue2: 0.0,
        max_depth: 0,
        nodes: BvhNodes::F32(vec![BvhNodeF32 {
            min,
            max,
            first_or_right: 0,
            count: indices.len() as u32,
        }]),
        vertices: BvhVertices::F32(verts),
        indices,
        tri_meta: None,
        raw_vertex_count: 0,
    }
}

fn make_two_quad_navmesh() -> NavMeshData {
    // Two 1024x1024 quads side by side at origin (0, 0), cs = 8 -> 128 cells per quad.
    // poly 0: [0..1024, 0..1024], Terrain Walkable, coarse z=0
    // poly 1: [1024..2048, 0..1024], Terrain Walkable, coarse z=0
    let mut m0 = PolyMeta {
        surface_tag: SurfaceTag::Walkable.as_u8(),
        flags: 0,
        band_id: 0,
    };
    m0.set_source_kind(PolySourceKind::Terrain);
    let mut m1 = PolyMeta {
        surface_tag: SurfaceTag::Walkable.as_u8(),
        flags: 0,
        band_id: 0,
    };
    m1.set_source_kind(PolySourceKind::Terrain);
    NavMeshData {
        rx: 20,
        ry: 18,
        cs: 8,
        ch: 2,
        flags: RNM1_FLAG_HAS_SOURCE_KIND,
        max_climb: 20,
        min_clearance: 46,
        spatial_grid_side: 1,
        vertices: vec![
            NavVertex { x_cell: 0, y_cell: 0, z: 0 },
            NavVertex { x_cell: 128, y_cell: 0, z: 0 },
            NavVertex { x_cell: 128, y_cell: 128, z: 0 },
            NavVertex { x_cell: 0, y_cell: 128, z: 0 },
            NavVertex { x_cell: 256, y_cell: 0, z: 0 },
            NavVertex { x_cell: 256, y_cell: 128, z: 0 },
        ],
        poly_vert_offsets: vec![0, 4, 8],
        poly_verts: vec![0, 1, 2, 3, 1, 4, 5, 2],
        poly_neighbors: vec![
            NO_POLY_NEIGHBOR,
            1,
            NO_POLY_NEIGHBOR,
            NO_POLY_NEIGHBOR,
            NO_POLY_NEIGHBOR,
            NO_POLY_NEIGHBOR,
            NO_POLY_NEIGHBOR,
            0,
        ],
        poly_meta: vec![m0, m1],
        portals: Vec::new(),
        spatial_offsets: vec![0, 2],
        spatial_polys: vec![0, 1],
        band_count: 1,
        max_layers_observed: 1,
        max_raw_layers_in_section: 1,
        layers_dropped: 0,
        neighbor_links: 2,
        vertical_portals: 0,
        seam_portals: 0,
    }
}

fn encode_with_detail(
    bvh: &BvhData,
    nm: &NavMeshData,
    detail: Option<&NavMeshDetail>,
) -> Vec<u8> {
    let mut bvh_bytes = Vec::new();
    bvh.encode_payload(&mut bvh_bytes);
    let mut nm_bytes = Vec::new();
    nm.encode_payload(&mut nm_bytes);
    let mut sections = vec![
        (SECTION_KIND_STATIC_LOS_BVH, SEC_FLAG_REQUIRED, bvh_bytes),
        (SECTION_KIND_NAVMESH, 0, nm_bytes),
    ];
    if let Some(d) = detail {
        let mut d_bytes = Vec::new();
        d.try_encode_payload(&mut d_bytes).expect("encode RDM1");
        sections.push((SECTION_KIND_NAVMESH_DETAIL, 0, d_bytes));
    }
    encode_container(header_params(), &sections)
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
fn rdm1_roundtrip_flat_omitted_and_diagonal_matched_sampling() {
    let nm = make_two_quad_navmesh();
    let mut nm_bytes = Vec::new();
    nm.encode_payload(&mut nm_bytes);
    let nm_crc = crc32(&nm_bytes);

    // poly 0: twisted quad with turned diagonal (i10-i01):
    //   v0=(0,0,0), v1=(1024,0,60), v2=(0,1024,60), v3=(1024,1024,0)
    //   On diagonal v1-v2, center (512,512) has z = 60.0 (whereas v0-v3 diagonal gives z = 0.0!).
    // poly 1: flat-omitted (None -> tri_count == 0, 0 B payload).
    let verts0 = vec![
        [0.0, 0.0, 0.0],
        [1024.0, 0.0, 60.0],
        [0.0, 1024.0, 60.0],
        [1024.0, 1024.0, 0.0],
    ];
    let tris0 = vec![[0u32, 2, 1], [1, 2, 3]];

    let detail = NavMeshDetail::build_from_polys(
        2,
        nm_crc,
        1.5,
        3.5,
        &[
            Some(PolyDetailInput {
                vertices: verts0,
                triangles: tris0,
                force_exact_f32: false,
            }),
            None,
        ],
    )
    .expect("build RDM1");

    assert_eq!(detail.rnm1_poly_count(), 2);
    assert_eq!(detail.non_empty_poly_count(), 1);
    assert_eq!(detail.terrain_interior_err_u(), 1.5);
    assert_eq!(detail.other_max_err_u(), 3.5);
    assert!(detail.has_poly_detail(0));
    assert!(!detail.has_poly_detail(1));
    assert_eq!(detail.descriptor(1).unwrap().tri_count, 0);
    assert_eq!(detail.descriptor(1).unwrap().data_offset, 0);
    let h0 = detail.poly_header(0).unwrap();
    assert!(!h0.is_exact_f32());
    assert!(!h0.uses_u16_indices());

    // Exact byte length: 36 header + 2*8 desc + (22 subhdr + 4*6 verts + 2*3 tris) = 104 bytes.
    assert_eq!(detail.serialized_bytes(), NAVMESH_DETAIL_HEADER_LEN + 16 + 22 + 24 + 6);

    let bvh = flat_bvh(
        [0.0, 0.0, -10.0],
        [2048.0, 1024.0, 100.0],
        vec![
            [0.0, 0.0, 0.0],
            [1024.0, 0.0, 60.0],
            [0.0, 1024.0, 60.0],
            [1024.0, 1024.0, 0.0],
            [1024.0, 0.0, 0.0],
            [2048.0, 0.0, 0.0],
            [2048.0, 1024.0, 0.0],
            [1024.0, 1024.0, 0.0],
        ],
        vec![[0, 2, 1], [1, 2, 3], [4, 5, 6], [4, 6, 7]],
    );

    let packed = encode_with_detail(&bvh, &nm, Some(&detail));
    let region = L2g2Region::from_bytes(&packed).expect("decode pack with RDM1");
    assert!(region.has_detail_mesh());
    assert!(region.ram_bytes() > detail.ram_bytes());

    // Diagonal-matched sub-tri accuracy: at center (512, 512) Z must be 60.0, not 0.0.
    let z_center = region.poly_detail_z_at_xy(0, 512.0, 512.0).unwrap();
    assert!((z_center - 60.0).abs() < 0.3, "expected ~60.0, got {z_center}");
    // In lower triangle (256, 256): w0=0.5, w1=0.25, w2=0.25 -> 0.5*0 + 0.5*60 = 30.0.
    let z_low = region.poly_detail_z_at_xy(0, 256.0, 256.0).unwrap();
    assert!((z_low - 30.0).abs() < 0.3, "expected ~30.0, got {z_low}");
    // In upper triangle (768, 768): w3=0.5, w1=0.25, w2=0.25 -> 30.0.
    let z_high = region.poly_detail_z_at_xy(0, 768.0, 768.0).unwrap();
    assert!((z_high - 30.0).abs() < 0.3, "expected ~30.0, got {z_high}");
    // Boundary tolerance (0.4u outside edge still resolves cleanly).
    let z_edge = region.poly_detail_z_at_xy(0, 512.0, -0.4).unwrap();
    assert!((z_edge - 30.0).abs() < 0.5, "expected ~30.0, got {z_edge}");

    // Flat-omitted poly 1 falls back cleanly to coarse poly_z_at_xy (0.0).
    assert_eq!(region.detail_mesh().unwrap().sample_poly_z_at_xy(1, 1536.0, 512.0), None);
    assert_eq!(region.poly_detail_z_at_xy(1, 1536.0, 512.0), Some(0.0));
    assert_eq!(region.poly_detail_z_at_xy(2, 0.0, 0.0), None);

    // decode_poly_mesh round-trips cleanly.
    let mut dv = Vec::new();
    let mut dt = Vec::new();
    let dh = region.detail_mesh().unwrap().decode_poly_mesh(0, &mut dv, &mut dt).unwrap();
    assert_eq!(dh, h0);
    assert_eq!(dv.len(), 4);
    assert_eq!(dt, vec![[0, 2, 1], [1, 2, 3]]);

    // Missing RDM1 (legacy v1/v2 pack) remains 100% valid.
    let legacy_packed = encode_with_detail(&bvh, &nm, None);
    let legacy_region = L2g2Region::from_bytes(&legacy_packed).expect("decode legacy pack");
    assert!(!legacy_region.has_detail_mesh());
    assert!(legacy_region.detail_mesh().is_none());
    assert_eq!(legacy_region.poly_detail_z_at_xy(0, 512.0, 512.0), Some(0.0));
}

#[test]
fn rdm1_u8_u16_exact_f32_promotion_and_overflow_errors() {
    // 1. 255 vertices -> u8 local indices.
    let verts_255: Vec<[f32; 3]> = (0..255)
        .map(|i| [i as f32, (i % 16) as f32 * 4.0, (i % 5) as f32 * 0.5])
        .collect();
    let tris_255 = vec![[0u32, 1, 254]];
    let mut b255 = NavMeshDetailBuilder::new(1, 0x1122_3344);
    b255.push_poly(&verts_255, &tris_255, false).unwrap();
    let d255 = b255.finish(1.0, 1.0).unwrap();
    assert!(!d255.poly_header(0).unwrap().uses_u16_indices());
    assert!(!d255.poly_header(0).unwrap().is_exact_f32());

    // 2. 300 vertices -> automatic u16 local indices.
    let verts_300: Vec<[f32; 3]> = (0..300)
        .map(|i| [i as f32, (i % 20) as f32 * 4.0, (i % 10) as f32 * 0.25])
        .collect();
    let tris_300 = vec![[0u32, 255, 299]];
    let mut b300 = NavMeshDetailBuilder::new(1, 0x5566_7788);
    b300.push_poly(&verts_300, &tris_300, false).unwrap();
    let d300 = b300.finish(0.5, 0.5).unwrap();
    let h300 = d300.poly_header(0).unwrap();
    assert!(h300.uses_u16_indices());
    let mut enc = Vec::new();
    d300.try_encode_payload(&mut enc).unwrap();
    let dec300 = NavMeshDetail::decode_payload(&enc).unwrap();
    let mut dv = Vec::new();
    let mut dt = Vec::new();
    dec300.decode_poly_mesh(0, &mut dv, &mut dt).unwrap();
    assert_eq!(dt, vec![[0u16, 255, 299]]);
    assert!(
        (dv[299][2] - verts_300[299][2]).abs() <= 0.125 + 1e-4,
        "quarter-unit quantization error exceeded 0.125u: got {}, expected {}",
        dv[299][2],
        verts_300[299][2]
    );

    // 3. Z span exceeding i16 quarter-unit range (±8191.75u) auto-promotes to exact f32.
    let verts_tall = vec![
        [0.0, 0.0, -10_000.0],
        [100.0, 0.0, 10_000.0],
        [0.0, 100.0, 0.123_45],
    ];
    let mut bt = NavMeshDetailBuilder::new(1, 0);
    bt.push_poly(&verts_tall, &[[0, 1, 2]], false).unwrap();
    let dtall = bt.finish(0.0, 0.0).unwrap();
    assert!(dtall.poly_header(0).unwrap().is_exact_f32());
    assert_eq!(dtall.poly_header(0).unwrap().sub_flags & DETAIL_DESC_FLAG_EXACT_F32, DETAIL_DESC_FLAG_EXACT_F32);
    let mut dv = Vec::new();
    let mut dt = Vec::new();
    dtall.decode_poly_mesh(0, &mut dv, &mut dt).unwrap();
    assert_eq!(dv, verts_tall);

    // 4. Reject > u16::MAX vertices and > u16::MAX triangles (zero silent truncation).
    let verts_too_many = vec![[0.0f32, 0.0, 0.0]; u16::MAX as usize + 1];
    let mut b_ov = NavMeshDetailBuilder::new(1, 0);
    let err_v = b_ov.push_poly(&verts_too_many, &[[0, 1, 2]], false).unwrap_err();
    assert!(err_v.to_string().contains("vert_count"));

    let tris_too_many = vec![[0u32, 1, 2]; u16::MAX as usize + 1];
    let mut b_ot = NavMeshDetailBuilder::new(1, 0);
    let err_t = b_ot.push_poly(&verts_tall, &tris_too_many, false).unwrap_err();
    assert!(err_t.to_string().contains("tri_count"));

    // 5. Reject out-of-range triangle index on encode AND on decode.
    let mut b_oob = NavMeshDetailBuilder::new(1, 0);
    assert!(b_oob.push_poly(&verts_tall, &[[0, 1, 3]], false).is_err());

    let mut bad_idx = enc.clone();
    let last = bad_idx.len() - 2;
    bad_idx[last..last + 2].copy_from_slice(&300u16.to_le_bytes());
    assert!(NavMeshDetail::decode_payload(&bad_idx).is_err());

    // 6. Reject vert_count > 255 claiming u8 indices on decode.
    let mut bad_flag = enc.clone();
    let sub_flag_off = NAVMESH_DETAIL_HEADER_LEN + 8;
    bad_flag[sub_flag_off] &= !DETAIL_DESC_FLAG_U16_INDICES;
    assert!(NavMeshDetail::decode_payload(&bad_flag).is_err());

    // 7. Reject non-finite vertex and negative/NaN error bounds.
    let mut b_nan = NavMeshDetailBuilder::new(1, 0);
    assert!(b_nan.push_poly(&[[0.0, 0.0, f32::NAN], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]], &[[0, 1, 2]], false).is_err());
    let b_err = NavMeshDetailBuilder::new(0, 0);
    assert!(b_err.finish(-0.1, 0.0).is_err());
}

#[test]
fn rdm1_rejects_bad_rnm1_crc_poly_count_missing_rnm1_and_section_crc() {
    let nm = make_two_quad_navmesh();
    let mut nm_bytes = Vec::new();
    nm.encode_payload(&mut nm_bytes);
    let nm_crc = crc32(&nm_bytes);

    let bvh = flat_bvh(
        [0.0, 0.0, -10.0],
        [2048.0, 1024.0, 100.0],
        vec![[0.0, 0.0, 0.0], [2048.0, 0.0, 0.0], [2048.0, 1024.0, 0.0]],
        vec![[0, 1, 2]],
    );

    // Bad rnm1_crc32
    let bad_crc = NavMeshDetail::build_from_polys(2, nm_crc ^ 0xDEAD_BEEF, 1.0, 1.0, &[None, None]).unwrap();
    let packed_bad_crc = encode_with_detail(&bvh, &nm, Some(&bad_crc));
    assert!(L2g2Region::from_bytes(&packed_bad_crc).is_err());

    // Bad rnm1_poly_count
    let bad_cnt = NavMeshDetail::build_from_polys(1, nm_crc, 1.0, 1.0, &[None]).unwrap();
    let packed_bad_cnt = encode_with_detail(&bvh, &nm, Some(&bad_cnt));
    assert!(L2g2Region::from_bytes(&packed_bad_cnt).is_err());

    // RDM1 present without RNM1
    let mut bvh_bytes = Vec::new();
    bvh.encode_payload(&mut bvh_bytes);
    let mut d_bytes = Vec::new();
    bad_cnt.encode_payload(&mut d_bytes);
    let no_nm = encode_container(
        header_params(),
        &[
            (SECTION_KIND_STATIC_LOS_BVH, SEC_FLAG_REQUIRED, bvh_bytes),
            (SECTION_KIND_NAVMESH_DETAIL, 0, d_bytes),
        ],
    );
    assert!(L2g2Region::from_bytes(&no_nm).is_err());

    // Corrupted section CRC32 on RDM1 (recompute outer CRCs)
    let good = NavMeshDetail::build_from_polys(2, nm_crc, 1.0, 1.0, &[None, None]).unwrap();
    let mut packed = encode_with_detail(&bvh, &nm, Some(&good));
    let reg = L2g2Region::from_bytes(&packed).unwrap();
    let d_off = reg.section_entry(SECTION_KIND_NAVMESH_DETAIL).unwrap().offset as usize;
    packed[d_off + 16] ^= 0x01;
    recompute_outer_crcs(&mut packed);
    assert!(
        L2g2Region::from_bytes(&packed)
            .unwrap_err()
            .to_string()
            .contains("section 0x0006 CRC32")
    );
}

#[test]
fn rdm1_drape_polyline_z_inserts_breakpoints_and_skips_flat() {
    let nm = make_two_quad_navmesh();
    let mut nm_bytes = Vec::new();
    nm.encode_payload(&mut nm_bytes);
    let nm_crc = crc32(&nm_bytes);

    // poly 0: hill peaking at (512, 512, +60), corners at z=0.
    let hill_verts = vec![
        [0.0, 0.0, 0.0],
        [1024.0, 0.0, 0.0],
        [1024.0, 1024.0, 0.0],
        [0.0, 1024.0, 0.0],
        [512.0, 512.0, 60.0],
    ];
    let hill_tris = vec![[0, 1, 4], [1, 2, 4], [2, 3, 4], [3, 0, 4]];

    let detail = NavMeshDetail::build_from_polys(
        2,
        nm_crc,
        1.0,
        1.0,
        &[
            Some(PolyDetailInput {
                vertices: hill_verts,
                triangles: hill_tris,
                force_exact_f32: false,
            }),
            None, // flat poly 1
        ],
    )
    .unwrap();

    // Across the hill: must insert interior crest breakpoint near x=512, z=60.
    let draped = detail.drape_polyline_z(
        &nm,
        &[[64.0, 512.0, 0.0], [960.0, 512.0, 0.0]],
        DETAIL_DEFAULT_DRAPE_EPS_U,
    );
    assert!(draped.len() >= 3, "expected crest breakpoint, got {draped:?}");
    let max_z = draped.iter().map(|p| p[2]).fold(f32::NEG_INFINITY, f32::max);
    assert!(max_z >= 55.0, "expected crest >= 55u, got {max_z}");
    assert!((draped.first().unwrap()[2] - 7.5).abs() < 1.5);
    assert!((draped.last().unwrap()[2] - 7.5).abs() < 1.5);

    // Across flat poly 1: must emit zero redundant interior points.
    let flat = detail.drape_polyline_z(
        &nm,
        &[[1100.0, 512.0, 0.0], [1980.0, 512.0, 0.0]],
        DETAIL_DEFAULT_DRAPE_EPS_U,
    );
    assert_eq!(flat.len(), 2);
    assert_eq!(flat[0][2], 0.0);
    assert_eq!(flat[1][2], 0.0);
}

#[test]
fn rdm1_remap_for_pruning_compacts_and_rejects_bad_maps() {
    let verts = vec![[0.0, 0.0, 0.0], [100.0, 0.0, 10.0], [0.0, 100.0, 20.0]];
    let detail = NavMeshDetail::build_from_polys(
        3,
        0xAAAA_BBBB,
        1.25,
        4.75,
        &[
            None,
            Some(PolyDetailInput {
                vertices: verts.clone(),
                triangles: vec![[0, 1, 2]],
                force_exact_f32: false,
            }),
            Some(PolyDetailInput {
                vertices: vec![[200.0, 0.0, 5.0], [300.0, 0.0, 15.0], [200.0, 100.0, 25.0]],
                triangles: vec![[0, 1, 2]],
                force_exact_f32: true,
            }),
        ],
    )
    .unwrap();

    // Drop old poly 1, swap old poly 2 -> 0 and old poly 0 -> 1.
    let remapped = detail
        .remap_for_pruning(&[Some(1), None, Some(0)], 2, 0x1234_5678)
        .expect("valid remap");
    assert_eq!(remapped.rnm1_poly_count(), 2);
    assert_eq!(remapped.rnm1_crc32(), 0x1234_5678);
    assert_eq!(remapped.non_empty_poly_count(), 1);
    assert_eq!(remapped.terrain_interior_err_u(), 1.25);
    assert_eq!(remapped.other_max_err_u(), 4.75);
    assert!(remapped.has_poly_detail(0));
    assert!(remapped.poly_header(0).unwrap().is_exact_f32());
    assert!(!remapped.has_poly_detail(1));
    assert!((remapped.sample_poly_z_at_xy(0, 225.0, 25.0).unwrap() - 12.5).abs() < 1e-3);

    // Reject wrong length, duplicate target, gap, out-of-range target.
    assert!(detail.remap_for_pruning(&[Some(0)], 1, 0).is_err());
    assert!(detail.remap_for_pruning(&[Some(0), Some(0), None], 1, 0).is_err());
    assert!(detail.remap_for_pruning(&[Some(0), None, None], 2, 0).is_err());
    assert!(detail.remap_for_pruning(&[Some(2), None, None], 2, 0).is_err());
}

#[test]
fn bvh_has_ceiling_within_clearance_boundary_no_overreach() {
    // Floor at z=0, ceiling at z=47.0 (1u above clearance=46.0).
    let bvh = flat_bvh(
        [0.0, 0.0, -4.0],
        [128.0, 128.0, 64.0],
        vec![
            [0.0, 0.0, 0.0],
            [128.0, 0.0, 0.0],
            [128.0, 128.0, 0.0],
            [0.0, 128.0, 0.0],
            [0.0, 0.0, 47.0],
            [128.0, 0.0, 47.0],
            [128.0, 128.0, 47.0],
            [0.0, 128.0, 47.0],
        ],
        vec![[0, 1, 2], [0, 2, 3], [4, 6, 5], [4, 7, 6]],
    );

    // Old buggy code started at z+2 with t_max=46 (reaching z=48) and falsely returned true!
    assert!(!bvh.has_ceiling_within(64.0, 64.0, 0.0, 46.0));
    assert!(!bvh.has_ceiling_within(64.0, 64.0, 0.0, 46.9));
    assert!(bvh.has_ceiling_within(64.0, 64.0, 0.0, 47.0));
    assert!(bvh.has_ceiling_within(64.0, 64.0, 0.0, 48.0));

    // Guarded edge cases: clearance <= 2.0 or non-finite -> false.
    assert!(!bvh.has_ceiling_within(64.0, 64.0, 0.0, 2.0));
    assert!(!bvh.has_ceiling_within(64.0, 64.0, 0.0, 1.0));
    assert!(!bvh.has_ceiling_within(64.0, 64.0, 0.0, 0.0));
    assert!(!bvh.has_ceiling_within(64.0, 64.0, 0.0, -5.0));
    assert!(!bvh.has_ceiling_within(64.0, 64.0, 0.0, f32::NAN));
    assert!(!bvh.has_ceiling_within(64.0, 64.0, 0.0, f32::INFINITY));
}

#[test]
fn container_rdm1_hill_valley_pinhole_guard_and_ground_following_walk() {
    // - poly 0 [0..1024, 0..1024]: Terrain hill rising to +60u at (512, 512) (coarse poly z=0)
    // - poly 1 [1024..2048, 0..1024]: Terrain valley dipping to -120u at (1536, 512) (coarse poly z=0)
    // Set terrain_interior_err_u=2.0, other_max_err_u=45.0 (outlier!) to verify the global
    // outlier does NOT widen terrain classification or pinhole guard.
    let nm = make_two_quad_navmesh();
    let mut nm_bytes = Vec::new();
    nm.encode_payload(&mut nm_bytes);
    let nm_crc = crc32(&nm_bytes);

    let hill_v = vec![
        [0.0, 0.0, 0.0],
        [1024.0, 0.0, 0.0],
        [1024.0, 1024.0, 0.0],
        [0.0, 1024.0, 0.0],
        [512.0, 512.0, 60.0],
    ];
    let hill_t = vec![[0, 1, 4], [1, 2, 4], [2, 3, 4], [3, 0, 4]];
    let valley_v = vec![
        [1024.0, 0.0, 0.0],
        [2048.0, 0.0, 0.0],
        [2048.0, 1024.0, 0.0],
        [1024.0, 1024.0, 0.0],
        [1536.0, 512.0, -120.0],
    ];
    let valley_t = vec![[0, 1, 4], [1, 2, 4], [2, 3, 4], [3, 0, 4]];

    let detail = NavMeshDetail::build_from_polys(
        2,
        nm_crc,
        2.0,
        45.0,
        &[
            Some(PolyDetailInput {
                vertices: hill_v.clone(),
                triangles: hill_t.clone(),
                force_exact_f32: false,
            }),
            Some(PolyDetailInput {
                vertices: valley_v.clone(),
                triangles: valley_t.clone(),
                force_exact_f32: false,
            }),
        ],
    )
    .unwrap();

    // Build matching BVH, plus a pinhole gap inside poly 0 at (200, 200) -> drop hits z=-100
    // wait: instead put a separate detached floating slab above poly 1 at (1800, 800, z=10)
    // and replace one tiny sub-area in poly 0 with a -10u pinhole drop (well inside outlier 45u!).
    let mut bvh_verts = hill_v.clone();
    bvh_verts.extend_from_slice(&valley_v);
    // Detached ledge 10u above poly 1 edge near (1900, 900) where detail_z ~= -15u -> gap > 3u!
    let ledge_base = bvh_verts.len() as u32;
    bvh_verts.extend_from_slice(&[
        [1850.0, 850.0, 10.0],
        [1950.0, 850.0, 10.0],
        [1950.0, 950.0, 10.0],
        [1850.0, 950.0, 10.0],
    ]);
    // Put a hole in valley at a tiny spot? Better: build a separate test region for pinhole.
    let mut bvh_tris = hill_t.clone();
    bvh_tris.extend(valley_t.iter().map(|t| [t[0] + 5, t[1] + 5, t[2] + 5]));
    bvh_tris.push([ledge_base, ledge_base + 1, ledge_base + 2]);
    bvh_tris.push([ledge_base, ledge_base + 2, ledge_base + 3]);

    let bvh = flat_bvh([-10.0, -10.0, -200.0], [2060.0, 1040.0, 200.0], bvh_verts, bvh_tris);
    let region = L2g2Region::from_bytes(&encode_with_detail(&bvh, &nm, Some(&detail))).unwrap();

    // Hill crest (+60u above coarse poly_z=0): floor_z_raw & dismount both match Walkable at +60u!
    let (fz_hill, tag_hill) = region.floor_z_raw(512.0, 512.0, 60.0, 40.0).unwrap();
    assert!((fz_hill - 60.0).abs() < 0.5, "got {fz_hill}");
    assert_eq!(tag_hill, SurfaceTag::Walkable);
    assert_eq!(
        region.safe_dismount_landing_raw([512.0, 512.0, 80.0], 46.0, 128.0),
        DismountOutcome::Allow { z: 60.0, tag: SurfaceTag::Walkable }
    );

    // Concave valley (-120u below coarse poly_z=0): returns exact -120u, NOT floating 0.0!
    let (fz_val, tag_val) = region.floor_z_raw(1536.0, 512.0, -120.0, 40.0).unwrap();
    assert!((fz_val - -120.0).abs() < 0.5, "got {fz_val}");
    assert_eq!(tag_val, SurfaceTag::Walkable);

    // Detached ledge above valley (gap ~20u < outlier other_max_err_u=45u, > tight terrain tol 3u):
    // must classify as DetachedFlat (NOT Walkable)!
    let (fz_ledge, tag_ledge) = region.floor_z_raw(1900.0, 900.0, 10.0, 5.0).unwrap();
    assert!((fz_ledge - 10.0).abs() < 0.5);
    assert_eq!(tag_ledge, SurfaceTag::DetachedFlat);

    // find_poly_containing_xy_near_z_raw uses detail Z on the hill crest.
    assert_eq!(region.find_poly_containing_xy_near_z_raw([512.0, 512.0, 60.0], 4.0), Some(0));
    assert_eq!(region.find_poly_containing_xy_near_z_raw([512.0, 512.0, 0.0], 4.0), None);

    // nearest_walkable_point_raw returns true detail Z inside the valley.
    let nearest = region.nearest_walkable_point_raw([1536.0, 512.0, -120.0], 64.0, 46.0).unwrap();
    assert!((nearest[2] - -120.0).abs() < 0.5, "got {nearest:?}");

    // walk_straight_end_server follows hill crest and returns exact detail Z (not flat poly_z=0).
    let (ok_walk, end_walk) = region.walk_straight_end_server(
        [64.0, 512.0, 7.5 + SERVER_Z_OFFSET],
        [512.0, 512.0, 60.0 + SERVER_Z_OFFSET],
        46.0,
    );
    assert!(ok_walk);
    assert!((end_walk[2] - (60.0 + SERVER_Z_OFFSET)).abs() < 0.5, "got {end_walk:?}");

    // Separate tight pinhole guard check: terrain detail at z=0, BVH drops to z=-10 (10u drop).
    // Even with other_max_err_u = 45.0, tight terrain_interior_err_u = 2.0 (tol = 3.0) catches it!
    let mut nm_pin = nm.clone();
    nm_pin.poly_vert_offsets = vec![0, 4];
    nm_pin.poly_verts = vec![0, 1, 2, 3];
    nm_pin.poly_neighbors = vec![NO_POLY_NEIGHBOR; 4];
    nm_pin.poly_meta = vec![nm.poly_meta[0]];
    nm_pin.spatial_offsets = vec![0, 1];
    nm_pin.spatial_polys = vec![0];
    let mut nm_pin_bytes = Vec::new();
    nm_pin.encode_payload(&mut nm_pin_bytes);
    let pin_detail = NavMeshDetail::build_from_polys(
        1,
        crc32(&nm_pin_bytes),
        2.0,
        45.0,
        &[Some(PolyDetailInput {
            vertices: vec![[0.0, 0.0, 0.0], [1024.0, 0.0, 0.0], [1024.0, 1024.0, 0.0], [0.0, 1024.0, 0.0]],
            triangles: vec![[0, 1, 2], [0, 2, 3]],
            force_exact_f32: false,
        })],
    )
    .unwrap();
    let pin_bvh = flat_bvh(
        [0.0, 0.0, -50.0],
        [1024.0, 1024.0, 50.0],
        vec![[0.0, 0.0, -10.0], [1024.0, 0.0, -10.0], [1024.0, 1024.0, -10.0], [0.0, 1024.0, -10.0]],
        vec![[0, 1, 2], [0, 2, 3]],
    );
    let pin_region =
        L2g2Region::from_bytes(&encode_with_detail(&pin_bvh, &nm_pin, Some(&pin_detail))).unwrap();
    let (pin_z, pin_tag) = pin_region.floor_z_raw(512.0, 512.0, 0.0, 20.0).unwrap();
    assert!((pin_z - 0.0).abs() < 1e-3, "pinhole at -10u must snap back to detail_z=0, got {pin_z}");
    assert_eq!(pin_tag, SurfaceTag::Walkable);
}

#[test]
fn rdm1_static_mesh_snap_up_headroom_low_lintel_and_floor_z_per_class_tol() {
    // Regression tests for verifier #13 findings:
    // - poly 0 [0..1024, 0..1024]: StaticMesh Walkable, RDM1 detail z=0.0
    //   - left half [0..512]: real upward BVH floor at z=+6.0 (> +4u, <= +12u)
    //   - right-lower [512..1024, 0..512]: ground z=0.0 + closed low lintel slab z=[8..10]
    //   - right-upper [512..1024, 512..1024]: real upward BVH floor at z=-8.0 (< -3u, >= -20u)
    // - poly 1 [1024..2048, 0..1024]: Terrain Walkable, RDM1 detail z=0.0, BVH pinhole at z=-10.0
    let mut nm = make_two_quad_navmesh();
    nm.poly_meta[0].set_source_kind(PolySourceKind::StaticMesh);
    nm.poly_meta[1].set_source_kind(PolySourceKind::Terrain);
    let mut nm_bytes = Vec::new();
    nm.encode_payload(&mut nm_bytes);
    let nm_crc = crc32(&nm_bytes);

    let detail = NavMeshDetail::build_from_polys(
        2,
        nm_crc,
        2.0,
        15.0,
        &[
            Some(PolyDetailInput {
                vertices: vec![
                    [0.0, 0.0, 0.0],
                    [1024.0, 0.0, 0.0],
                    [1024.0, 1024.0, 0.0],
                    [0.0, 1024.0, 0.0],
                ],
                triangles: vec![[0, 1, 2], [0, 2, 3]],
                force_exact_f32: false,
            }),
            Some(PolyDetailInput {
                vertices: vec![
                    [1024.0, 0.0, 0.0],
                    [2048.0, 0.0, 0.0],
                    [2048.0, 1024.0, 0.0],
                    [1024.0, 1024.0, 0.0],
                ],
                triangles: vec![[0, 1, 2], [0, 2, 3]],
                force_exact_f32: false,
            }),
        ],
    )
    .unwrap();

    let verts = vec![
        // poly 0 left half: upward floor at z=+6
        [0.0, 0.0, 6.0],
        [512.0, 0.0, 6.0],
        [512.0, 1024.0, 6.0],
        [0.0, 1024.0, 6.0],
        // poly 0 right-lower: ground z=0 + closed low lintel slab z=[8..10]
        [512.0, 0.0, 0.0],
        [1024.0, 0.0, 0.0],
        [1024.0, 512.0, 0.0],
        [512.0, 512.0, 0.0],
        [560.0, 48.0, 8.0],
        [976.0, 48.0, 8.0],
        [976.0, 464.0, 8.0],
        [560.0, 464.0, 8.0],
        [560.0, 48.0, 10.0],
        [976.0, 48.0, 10.0],
        [976.0, 464.0, 10.0],
        [560.0, 464.0, 10.0],
        // poly 0 right-upper: real upward floor at z=-8
        [512.0, 512.0, -8.0],
        [1024.0, 512.0, -8.0],
        [1024.0, 1024.0, -8.0],
        [512.0, 1024.0, -8.0],
        // poly 1 Terrain pinhole at z=-10
        [1024.0, 0.0, -10.0],
        [2048.0, 0.0, -10.0],
        [2048.0, 1024.0, -10.0],
        [1024.0, 1024.0, -10.0],
    ];
    let indices = vec![
        [0, 1, 2], [0, 2, 3],
        [4, 5, 6], [4, 6, 7],
        [8, 10, 9], [8, 11, 10], // underside -Z
        [12, 13, 14], [12, 14, 15], // top +Z
        [16, 17, 18], [16, 18, 19],
        [20, 21, 22], [20, 22, 23],
    ];
    let bvh = flat_bvh([0.0, 0.0, -50.0], [2048.0, 1024.0, 50.0], verts, indices);
    let region = L2g2Region::from_bytes(&encode_with_detail(&bvh, &nm, Some(&detail))).unwrap();

    // 1. StaticMesh +6u floor above RDM1: must snap up to +6u, keep headroom, and walk cleanly.
    assert!((region.snap_to_local_bvh_floor_raw([256.0, 512.0, 0.0]) - 6.0).abs() < 1e-3);
    assert!(region.has_headroom_at_navmesh_point_raw([256.0, 512.0, 0.0], 46.0));
    let (ok_walk, _) = region.walk_straight_end_raw([64.0, 512.0, 0.0], [448.0, 512.0, 0.0], 46.0);
    assert!(ok_walk, "walk over StaticMesh floor +6u above RDM1 must succeed");

    // 2. Low lintel slab z=[8..10] with RDM1 present must still be rejected by underside guard.
    assert!((region.snap_to_local_bvh_floor_raw([768.0, 256.0, 0.0]) - 0.0).abs() < 1e-3);
    assert!(!region.has_headroom_at_navmesh_point_raw([768.0, 256.0, 0.0], 46.0));

    // 3. StaticMesh real upward floor at -8u (within capped non-terrain tol=16u): returns -8u.
    let (sm_z, sm_tag) = region.floor_z_raw(768.0, 768.0, 0.0, 20.0).unwrap();
    assert!((sm_z - -8.0).abs() < 1e-3, "expected real BVH -8u, got {sm_z}");
    assert_eq!(sm_tag, SurfaceTag::Walkable);

    // 4. Terrain pinhole at -10u (outside tight terrain tol=3u): snaps back to RDM1 z=0.0.
    let (ter_z, ter_tag) = region.floor_z_raw(1536.0, 512.0, 0.0, 20.0).unwrap();
    assert!((ter_z - 0.0).abs() < 1e-3, "Terrain pinhole must snap to 0.0, got {ter_z}");
    assert_eq!(ter_tag, SurfaceTag::Walkable);

    // 5. Huge skinny triangle boundary query must remain finite (no NaN/inf).
    let skinny = NavMeshDetail::build_from_polys(
        1,
        0,
        0.0,
        0.0,
        &[Some(PolyDetailInput {
            vertices: vec![
                [0.0, 0.0, 10.0],
                [10_000.0, 0.0, 20.0],
                [10_000.0, 1e-4, 30.0],
            ],
            triangles: vec![[0, 1, 2]],
            force_exact_f32: true,
        })],
    )
    .unwrap();
    let z_skinny = skinny.sample_poly_z_at_xy(0, 5000.0, 0.5).unwrap();
    assert!(z_skinny.is_finite(), "skinny tri fallback must be finite, got {z_skinny}");
}
