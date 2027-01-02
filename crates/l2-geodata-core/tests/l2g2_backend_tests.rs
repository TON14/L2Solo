#![forbid(unsafe_code)]

//! Synthetic and env-gated real-sample integration tests for the dual-mode
//! `l2-geodata-core` backend (`l2j`, `l2g2`, `ab-shadow`).

use std::path::PathBuf;
use std::sync::Arc;

use l2_geodata_core::{
    AbShadowStats, CastleBarriers, CastleDoorPlane, DismountOutcome, DynamicBarriers,
    GeodataBackend, GeodataFormat, GeodataWorld, L2G2_DISMOUNT_SEARCH_RADIUS,
    L2G2_MIN_WALK_CLEARANCE, L2g2Backend, L2g2Region, L2g2WithBarriers, LegacyL2jBackend,
    ObstacleShape, RegionData, SERVER_Z_OFFSET, SHADOW_SAMPLE_CAP, ShadowMismatchSample, ShadowOp,
    SurfaceTag,
};
use l2g2_core::{
    BvhData, BvhNodeF32, BvhNodes, BvhVertices, EncodeHeaderParams, MIN_RELOCATE_COMPONENT_POLYS,
    NO_POLY_NEIGHBOR, NavMeshData, NavVertex, PolyMeta, SEC_FLAG_REQUIRED, SECTION_KIND_NAVMESH,
    SECTION_KIND_STATIC_LOS_BVH, SECTION_KIND_WATER_VOLUMES, WaterKind, WaterVolumeRecord,
    WaterVolumeShape, WaterVolumesData, ZFrame, encode_container,
};

fn build_region_bytes(
    rx: u8,
    ry: u8,
    tris: Vec<[[f32; 3]; 3]>,
    navmesh: Option<NavMeshData>,
) -> Vec<u8> {
    let mut vertices = Vec::with_capacity(tris.len() * 3);
    let mut indices = Vec::with_capacity(tris.len());
    let mut min_b = [f32::INFINITY; 3];
    let mut max_b = [f32::NEG_INFINITY; 3];
    for tri in tris {
        let base = vertices.len() as u32;
        for p in tri {
            for a in 0..3 {
                min_b[a] = min_b[a].min(p[a]);
                max_b[a] = max_b[a].max(p[a]);
            }
            vertices.push(p);
        }
        indices.push([base, base + 1, base + 2]);
    }
    if vertices.is_empty() {
        min_b = [0.0, 0.0, 0.0];
        max_b = [1.0, 1.0, 1.0];
    }
    let root = BvhNodeF32 {
        min: min_b,
        max: max_b,
        first_or_right: 0,
        count: indices.len() as u32,
    };
    let (scale, inv_scale) = BvhData::compute_region_scaling(min_b, max_b);
    let bvh = BvhData {
        origin_min: min_b,
        aabb_max: max_b,
        scale,
        inv_scale,
        max_quant_error_ue2: 0.0,
        max_depth: 1,
        nodes: BvhNodes::F32(vec![root]),
        vertices: BvhVertices::F32(vertices),
        indices,
        tri_meta: None,
        raw_vertex_count: 0,
    };
    let mut bvh_payload = Vec::new();
    bvh.encode_payload(&mut bvh_payload);

    let mut sections = vec![(SECTION_KIND_STATIC_LOS_BVH, SEC_FLAG_REQUIRED, bvh_payload)];
    if let Some(nm) = navmesh {
        let mut nm_payload = Vec::new();
        nm.encode_payload(&mut nm_payload);
        sections.push((SECTION_KIND_NAVMESH, SEC_FLAG_REQUIRED, nm_payload));
    }

    let z_origin = min_b[2].floor() as i32;
    let z_span = (max_b[2] - min_b[2]).ceil().max(1.0) as u32;
    encode_container(
        EncodeHeaderParams {
            schema_major: 1,
            schema_minor: 0,
            rx,
            ry,
            z_frame: ZFrame::RawUe2,
            cs: 16,
            ch: 4,
            max_slope_deg_x100: 4500,
            min_clearance_u: 46,
            z_origin_raw: z_origin,
            z_span_raw: z_span,
        },
        &sections,
    )
}

fn quad_tris(x0: f32, y0: f32, x1: f32, y1: f32, z: f32) -> [[[f32; 3]; 3]; 2] {
    [
        [[x0, y0, z], [x1, y0, z], [x1, y1, z]],
        [[x0, y0, z], [x1, y1, z], [x0, y1, z]],
    ]
}

fn build_navmesh_with_quads(rx: u8, ry: u8, quads: &[(u16, u16, u16, u16, i16, SurfaceTag)]) -> NavMeshData {
    let mut vertices = Vec::with_capacity(quads.len() * 4);
    let mut poly_vert_offsets = vec![0u32];
    let mut poly_verts = Vec::with_capacity(quads.len() * 4);
    let mut poly_neighbors = Vec::with_capacity(quads.len() * 4);
    let mut poly_meta = Vec::with_capacity(quads.len());
    let mut spatial_polys = Vec::with_capacity(quads.len());

    for (idx, &(x0, y0, x1, y1, z, tag)) in quads.iter().enumerate() {
        let base = vertices.len() as u32;
        vertices.push(NavVertex { x_cell: x0, y_cell: y0, z });
        vertices.push(NavVertex { x_cell: x1, y_cell: y0, z });
        vertices.push(NavVertex { x_cell: x1, y_cell: y1, z });
        vertices.push(NavVertex { x_cell: x0, y_cell: y1, z });
        poly_verts.extend_from_slice(&[base, base + 1, base + 2, base + 3]);
        poly_neighbors.extend_from_slice(&[NO_POLY_NEIGHBOR; 4]);
        poly_vert_offsets.push(poly_verts.len() as u32);
        poly_meta.push(PolyMeta {
            surface_tag: tag.as_u8(),
            flags: 0,
            band_id: 0,
        });
        spatial_polys.push(idx as u32);
    }

    NavMeshData {
        rx,
        ry,
        cs: 16,
        ch: 4,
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
        band_count: 1,
        max_layers_observed: 1,
        max_raw_layers_in_section: 1,
        layers_dropped: 0,
        neighbor_links: 0,
        vertical_portals: 0,
        seam_portals: 0,
    }
}

fn empty_barriers() -> DynamicBarriers<'static> {
    DynamicBarriers {
        garden_closed: false,
        siege_masks: &[],
        clan_hall_closed_mask: 0,
    }
}

/// Builds a synthetic region `20_18` (`ox=0, oy=0`) with:
/// - a connected 64-poly `Walkable` ground floor strip at `raw_z = 0` (`server_z = 26`)
/// - an isolated 1-poly `Ramp` eave at `raw_z = 200` near `(x=160, y=160)`
/// - a `Roof` slab at `raw_z = 250` over `(x=16..240, y=16..240)`
fn build_synthetic_roof_and_eave_region() -> Arc<L2g2Region> {
    let mut tris = Vec::new();
    tris.extend(quad_tris(0.0, 0.0, 1024.0, 1024.0, 0.0));
    tris.extend(quad_tris(16.0, 16.0, 240.0, 240.0, 250.0));
    tris.extend(quad_tris(96.0, 96.0, 160.0, 160.0, 200.0));

    let mut quads = Vec::new();
    // 64 connected walkable ground tiles arranged in an 8x8 grid of 8-cell (128u) squares.
    for gx in 0..8u16 {
        for gy in 0..8u16 {
            quads.push((gx * 8, gy * 8, (gx + 1) * 8, (gy + 1) * 8, 0i16, SurfaceTag::Walkable));
        }
    }
    let eave_pid = quads.len() as u32;
    quads.push((6, 6, 10, 10, 200i16, SurfaceTag::Ramp));
    let roof_pid = quads.len() as u32;
    quads.push((1, 1, 15, 15, 250i16, SurfaceTag::Roof));

    let mut nm = build_navmesh_with_quads(20, 18, &quads);
    let mut neighbor_links = 0usize;
    for gx in 0..8usize {
        for gy in 0..8usize {
            let pid = gx * 8 + gy;
            let base = nm.poly_vert_offsets[pid] as usize;
            if gy > 0 {
                nm.poly_neighbors[base] = (gx * 8 + (gy - 1)) as u32;
                neighbor_links += 1;
            }
            if gx + 1 < 8 {
                nm.poly_neighbors[base + 1] = ((gx + 1) * 8 + gy) as u32;
                neighbor_links += 1;
            }
            if gy + 1 < 8 {
                nm.poly_neighbors[base + 2] = (gx * 8 + (gy + 1)) as u32;
                neighbor_links += 1;
            }
            if gx > 0 {
                nm.poly_neighbors[base + 3] = ((gx - 1) * 8 + gy) as u32;
                neighbor_links += 1;
            }
        }
    }
    nm.neighbor_links = neighbor_links;
    assert_eq!(nm.poly_meta[eave_pid as usize].surface_tag, SurfaceTag::Ramp.as_u8());
    assert_eq!(nm.poly_meta[roof_pid as usize].surface_tag, SurfaceTag::Roof.as_u8());
    assert!(nm.poly_count() >= MIN_RELOCATE_COMPONENT_POLYS);

    let bytes = build_region_bytes(20, 18, tris, Some(nm));
    Arc::new(L2g2Region::from_bytes(&bytes).expect("decode synthetic l2g2 region"))
}

fn build_flat_l2j_region(z: i16) -> Arc<RegionData> {
    let mut bytes = Vec::with_capacity(65_536 * 3);
    for _ in 0..65_536 {
        bytes.push(0); // flat block (always NSWE = 0x0f)
        bytes.extend_from_slice(&z.to_le_bytes());
    }
    Arc::new(RegionData::from_l2j_bytes(bytes).expect("valid flat l2j region"))
}

fn build_complex_l2j_region(z: i16, nswe: u8) -> Arc<RegionData> {
    let raw_val = (((z & !7) as u16) | u16::from(nswe & 0x0f)).to_le_bytes();
    let mut block = [0u8; 129];
    block[0] = 1; // complex block (64 cells, 2 bytes each)
    for chunk in block[1..].as_chunks_mut::<2>().0 {
        *chunk = raw_val;
    }
    let mut bytes = Vec::with_capacity(65_536 * block.len());
    for _ in 0..65_536 {
        bytes.extend_from_slice(&block);
    }
    Arc::new(RegionData::from_l2j_bytes(bytes).expect("valid complex l2j region"))
}

#[test]
fn l2j_default_format_and_legacy_dismount_unchanged() {
    assert_eq!(GeodataFormat::default(), GeodataFormat::L2j);
    assert_eq!(GeodataFormat::parse("l2j"), Some(GeodataFormat::L2j));
    assert_eq!(GeodataFormat::parse("L2G2"), Some(GeodataFormat::L2g2));
    assert_eq!(GeodataFormat::parse("ab-shadow"), Some(GeodataFormat::AbShadow));
    assert_eq!(GeodataFormat::parse("ab_shadow"), Some(GeodataFormat::AbShadow));
    assert_eq!(GeodataFormat::parse("unknown"), None);

    let mut world = GeodataWorld::new();
    world
        .register_shared_region(20, 18, build_flat_l2j_region(0))
        .expect("register flat l2j region");
    let mut backend = LegacyL2jBackend::new(&mut world);
    assert_eq!(backend.format(), GeodataFormat::L2j);
    assert_eq!(backend.floor_z(128, 128, 32), Some(0));
    assert_eq!(
        backend.safe_dismount_landing(128, 128, 500, L2G2_MIN_WALK_CLEARANCE, L2G2_DISMOUNT_SEARCH_RADIUS),
        DismountOutcome::Allow {
            z: 0.0,
            tag: SurfaceTag::Walkable,
        }
    );

    // Closed cell (`nswe == 0`) must deny dismount in legacy mode.
    world
        .register_shared_region(20, 18, build_complex_l2j_region(0, 0x00))
        .expect("register closed complex l2j region");
    let mut backend = LegacyL2jBackend::new(&mut world);
    assert_eq!(
        backend.safe_dismount_landing(128, 128, 32, L2G2_MIN_WALK_CLEARANCE, L2G2_DISMOUNT_SEARCH_RADIUS),
        DismountOutcome::Deny
    );
}

#[test]
fn synthetic_l2g2_z_offset_ceiling_los_and_eye_calibration() {
    let region = build_synthetic_roof_and_eave_region();
    let mut backend = L2g2Backend::new();
    backend.register_shared_region(20, 18, region);
    let world = GeodataWorld::new();

    // Server Z = raw Z (0) + SERVER_Z_OFFSET (26).
    let expected_floor = SERVER_Z_OFFSET.round() as i32;
    assert_eq!(backend.floor_z(512, 512, expected_floor), Some(expected_floor));

    // Skill 2025 ceiling check (300u): under roof at raw_z=250 -> true; open sky at (512,512) -> false.
    assert_eq!(backend.has_ceiling_within(128, 128, expected_floor, 300), Some(true));
    assert_eq!(backend.has_ceiling_within(512, 512, expected_floor, 300), Some(false));

    // Roof LOS blocking between floor (`server_z=26`) and above roof (`server_z=376`).
    assert!(!backend.has_line_of_sight(
        (128, 128, expected_floor),
        (128, 128, expected_floor + 350),
        &world,
        empty_barriers(),
    ));
    // Open ground LOS remains clear.
    assert!(backend.has_line_of_sight(
        (512, 512, expected_floor),
        (768, 768, expected_floor),
        &world,
        empty_barriers(),
    ));

    // Verify calibrated eye offset (`48u`) shoots cleanly over a low 20u curb while blocking a 96u wall.
    let mut wall_tris = Vec::new();
    wall_tris.extend(quad_tris(0.0, 0.0, 1024.0, 1024.0, 0.0));
    // Low curb at x=300 spanning raw_z=[0, 20].
    wall_tris.push([[300.0, 0.0, 0.0], [300.0, 200.0, 0.0], [300.0, 200.0, 20.0]]);
    wall_tris.push([[300.0, 0.0, 0.0], [300.0, 200.0, 20.0], [300.0, 0.0, 20.0]]);
    // Tall wall at x=500 spanning raw_z=[0, 96].
    wall_tris.push([[500.0, 0.0, 0.0], [500.0, 200.0, 0.0], [500.0, 200.0, 96.0]]);
    wall_tris.push([[500.0, 0.0, 0.0], [500.0, 200.0, 96.0], [500.0, 0.0, 96.0]]);
    let wall_region =
        Arc::new(L2g2Region::from_bytes(&build_region_bytes(20, 18, wall_tris, None)).unwrap());
    backend.register_shared_region(20, 18, wall_region);
    // Eye ray at raw_z=48 clears the 20u curb...
    assert!(backend.has_line_of_sight(
        (200, 100, expected_floor),
        (400, 100, expected_floor),
        &world,
        empty_barriers(),
    ));
    // ...and is blocked by the 96u wall.
    assert!(!backend.has_line_of_sight(
        (400, 100, expected_floor),
        (600, 100, expected_floor),
        &world,
        empty_barriers(),
    ));
}

#[test]
fn synthetic_l2g2_dismount_skips_isolated_ramp_and_respects_radius() {
    let region = build_synthetic_roof_and_eave_region();
    let mut backend = L2g2Backend::new();
    backend.register_shared_region(20, 18, region);
    let world = GeodataWorld::new();
    let mut wrapped = L2g2WithBarriers::new(&mut backend, &world);

    // Open ground allows directly in server Z frame (`0 + 26 = 26`).
    match wrapped.safe_dismount_landing(512, 512, 200, L2G2_MIN_WALK_CLEARANCE, L2G2_DISMOUNT_SEARCH_RADIUS) {
        DismountOutcome::Allow { z, tag } => {
            assert_eq!(tag, SurfaceTag::Walkable);
            assert!((z - SERVER_Z_OFFSET).abs() < 1.0, "expected server_z=26, got {z}");
        }
        other => panic!("expected Allow over open ground, got {other:?}"),
    }

    // Above roof with radius 0 denies.
    assert_eq!(
        wrapped.safe_dismount_landing(128, 128, 350, L2G2_MIN_WALK_CLEARANCE, 0.0),
        DismountOutcome::Deny
    );

    // Above roof with radius 640 skips the isolated 1-poly Ramp (`raw_z=200`) and relocates to
    // the 64-poly connected Walkable floor (`raw_z=0` -> `server_z=26`).
    match wrapped.safe_dismount_landing(128, 128, 350, L2G2_MIN_WALK_CLEARANCE, 640.0) {
        DismountOutcome::Relocate { z, tag, .. } => {
            assert_eq!(tag, SurfaceTag::Walkable, "must skip isolated Ramp eave");
            assert!(
                (z - SERVER_Z_OFFSET).abs() < 1.0,
                "expected connected ground server_z=26, got {z}"
            );
        }
        other => panic!("expected Relocate to connected Walkable floor, got {other:?}"),
    }
}

#[test]
fn dynamic_barriers_and_virtual_obstacles_precede_l2g2_static_mesh() {
    let region = build_synthetic_roof_and_eave_region();
    let mut backend = L2g2Backend::new();
    backend.register_shared_region(20, 18, region);

    let mut world = GeodataWorld::new();
    // Closed siege door plane across x=600 (`y in [400, 800]`, `z in [-100, 200]`).
    let door = CastleDoorPlane {
        pos_x: 600.0,
        pos_y: 600.0,
        pos_z: 26.0,
        tx: 0.0,
        ty: 1.0,
        nx: -1.0,
        ny: 0.0,
        min_z: -100.0,
        max_z: 200.0,
        min_along: 400.0,
        max_along: 800.0,
        plane: -600.0,
    };
    world
        .set_siege_castles(vec![CastleBarriers {
            bounds: [580.0, 400.0, -100.0, 620.0, 800.0, 200.0],
            doors: vec![door],
        }])
        .expect("register castle door");

    let open_masks = [0i32];
    let closed_masks = [1i32];
    let open = DynamicBarriers {
        garden_closed: false,
        siege_masks: &open_masks,
        clan_hall_closed_mask: 0,
    };
    let closed = DynamicBarriers {
        garden_closed: false,
        siege_masks: &closed_masks,
        clan_hall_closed_mask: 0,
    };

    // Open door lets static L2G2 LOS and straight walk pass.
    assert!(backend.has_line_of_sight((500, 600, 26), (700, 600, 26), &world, open));
    assert!(backend.walk_straight_end((500, 600, 26), (700, 600, 26), &world, open).0);
    // Closed door MUST block even though static BVH/NavMesh has no door geometry.
    assert!(!backend.has_line_of_sight((500, 600, 26), (700, 600, 26), &world, closed));
    assert!(!backend.walk_straight_end((500, 600, 26), (700, 600, 26), &world, closed).0);

    // Virtual obstacle blocks walkability and dismount even on open Walkable NavMesh.
    world
        .set_region_obstacles(
            20,
            18,
            vec![ObstacleShape::Circle {
                x: 800.0,
                y: 800.0,
                r_sq: 64.0 * 64.0,
            }],
        )
        .expect("register virtual obstacle");
    assert_eq!(backend.stand_point_walkable(800, 800, 26, 128, &world), Some(false));
    assert_eq!(
        backend.safe_dismount_landing(800, 800, 200, L2G2_MIN_WALK_CLEARANCE, 0.0, &world),
        DismountOutcome::Deny
    );
}

#[test]
fn ab_shadow_stats_are_bounded_and_count_all_ops() {
    let mut stats = AbShadowStats::default();
    let ops = [
        ShadowOp::FloorZ,
        ShadowOp::WalkStraight,
        ShadowOp::LineOfSight,
        ShadowOp::CeilingWithin,
    ];
    for i in 0..(SHADOW_SAMPLE_CAP + 20) {
        stats.record_check();
        stats.record_mismatch(ShadowMismatchSample {
            op: ops[i % ops.len()],
            from: (i as i32, 0, 0),
            to: None,
            l2j: "a".to_string(),
            l2g2: "b".to_string(),
        });
    }
    assert_eq!(stats.samples.len(), SHADOW_SAMPLE_CAP);
    assert_eq!(stats.total_checks, (SHADOW_SAMPLE_CAP + 20) as u64);
    assert_eq!(stats.total_mismatches(), (SHADOW_SAMPLE_CAP + 20) as u64);
    assert!(stats.floor_z_mismatches > 0);
    assert!(stats.walk_straight_mismatches > 0);
    assert!(stats.los_mismatches > 0);
    assert!(stats.ceiling_mismatches > 0);
}

fn sample_dir() -> Option<PathBuf> {
    let raw = std::env::var("L2G2_SAMPLE_DIR").ok()?;
    let p = PathBuf::from(raw);
    p.is_dir().then_some(p)
}

#[test]
fn real_samples_magic_shop_sw_and_dion_smith() {
    let Some(dir) = sample_dir() else {
        eprintln!("skipping real_samples_magic_shop_sw_and_dion_smith: L2G2_SAMPLE_DIR not set");
        return;
    };

    let r17 = Arc::new(L2g2Region::from_file(dir.join("17_25.l2g2")).expect("load 17_25.l2g2"));
    let r20 = Arc::new(L2g2Region::from_file(dir.join("20_22.l2g2")).expect("load 20_22.l2g2"));

    let mut backend = L2g2Backend::new();
    backend.register_shared_region(17, 25, r17);
    backend.register_shared_region(20, 22, r20);

    let mut world = GeodataWorld::new();
    let sz = |raw_z: f32| (raw_z + SERVER_Z_OFFSET).round() as i32;

    // 17_25 Magic Shop SW doorway walkability (`h=46u` & `h=56u`) across both doorway halves.
    let door_a = (-84_504, 240_808, sz(-3746.0));
    let door_b = (-84_472, 240_856, sz(-3746.0));
    assert_eq!(backend.has_ceiling_within(door_a.0, door_a.1, door_a.2, 46), Some(false));
    assert_eq!(backend.has_ceiling_within(door_a.0, door_a.1, door_a.2, 56), Some(false));
    assert_eq!(backend.has_ceiling_within(door_b.0, door_b.1, door_b.2, 46), Some(false));
    assert_eq!(backend.has_ceiling_within(door_b.0, door_b.1, door_b.2, 56), Some(false));
    assert_eq!(backend.stand_point_walkable(door_a.0, door_a.1, door_a.2, 128, &world), Some(true));
    assert_eq!(backend.stand_point_walkable(door_b.0, door_b.1, door_b.2, 128, &world), Some(true));
    backend.set_min_walk_clearance(46.0);
    assert!(backend.walk_straight_end(door_a, door_b, &world, empty_barriers()).0);
    backend.set_min_walk_clearance(56.0);
    assert!(backend.walk_straight_end(door_a, door_b, &world, empty_barriers()).0);
    backend.set_min_walk_clearance(46.0);

    // 17_25 street LOS (`street_a -> street_b`) and ceiling (skill 2025, 300u).
    assert!(backend.has_line_of_sight(
        (-84_760, 240_808, sz(-3754.0)),
        (-84_920, 240_808, sz(-3754.0)),
        &world,
        empty_barriers(),
    ));
    assert_eq!(backend.has_ceiling_within(-84_760, 240_808, sz(-3754.0), 300), Some(false));
    assert_eq!(backend.has_ceiling_within(-84_504, 240_808, sz(-3746.0), 300), Some(true));
    assert!(!backend.has_line_of_sight(
        (-84_984, 240_328, sz(-3754.0)),
        (-84_984, 240_328, sz(-3451.0)),
        &world,
        empty_barriers(),
    ));
    assert_eq!(
        backend.safe_dismount_landing(-84_984, 240_328, sz(-3351.0), 46.0, 0.0, &world),
        DismountOutcome::Deny
    );
    match backend.safe_dismount_landing(-84_984, 240_328, sz(-3351.0), 46.0, 640.0, &world) {
        DismountOutcome::Relocate { z, tag, .. } => {
            assert_eq!(tag, SurfaceTag::Walkable);
            assert!(
                z < -3650.0,
                "17_25 roof dismount must skip isolated z=-3604 ledges and hit street floor, got server_z={z}"
            );
        }
        other => panic!("expected 17_25 Relocate to street floor, got {other:?}"),
    }

    // Virtual obstacle precedence over real 17_25 Talking Island ground.
    world
        .set_region_obstacles(
            17,
            25,
            vec![ObstacleShape::Circle {
                x: -84_760.0,
                y: 240_808.0,
                r_sq: 32.0 * 32.0,
            }],
        )
        .expect("register virtual obstacle");
    assert_eq!(backend.stand_point_walkable(-84_760, 240_808, sz(-3754.0), 128, &world), Some(false));
    assert_eq!(
        backend.safe_dismount_landing(-84_760, 240_808, sz(-3554.0), 46.0, 0.0, &world),
        DismountOutcome::Deny
    );
    let _ = world.set_region_obstacles(17, 25, Vec::new());

    // 20_22 Dion Smith doorway ceiling `2025`, roof LOS blocking, and roof dismount.
    assert_eq!(backend.has_ceiling_within(19_314, 143_022, sz(-3042.0), 300), Some(true));
    assert!(!backend.has_line_of_sight(
        (18_834, 143_118, sz(-3038.0)),
        (18_834, 143_118, sz(-2654.5)),
        &world,
        empty_barriers(),
    ));
    assert_eq!(
        backend.safe_dismount_landing(18_834, 143_118, sz(-2554.5), 46.0, 0.0, &world),
        DismountOutcome::Deny
    );
    match backend.safe_dismount_landing(18_834, 143_118, sz(-2554.5), 46.0, 640.0, &world) {
        DismountOutcome::Relocate { z, tag, .. } => {
            assert_eq!(tag, SurfaceTag::Walkable);
            assert!(
                z < -2950.0,
                "20_22 Dion Smith roof dismount must skip isolated Ramp z=-2634.95 and loft z=-2880, got server_z={z}"
            );
        }
        other => panic!("expected 20_22 Relocate to connected ground floor, got {other:?}"),
    }
}

fn build_connected_grid_region(
    rx: u8,
    ry: u8,
    cols: usize,
    rows: usize,
    cell_step: u16,
    hole_cells: &[(usize, usize)],
) -> Arc<L2g2Region> {
    let ox = ((i32::from(rx) - 20) * 32_768) as f32;
    let oy = ((i32::from(ry) - 18) * 32_768) as f32;
    let total_w = f32::from(cols as u16 * cell_step) * 16.0;
    let total_h = f32::from(rows as u16 * cell_step) * 16.0;
    let tris = quad_tris(ox, oy, ox + total_w, oy + total_h, 0.0).to_vec();

    let mut quads = Vec::new();
    let mut pid_map = vec![vec![None; rows]; cols];
    for (cx, col) in pid_map.iter_mut().enumerate().take(cols) {
        for (cy, slot) in col.iter_mut().enumerate().take(rows) {
            if hole_cells.contains(&(cx, cy)) {
                continue;
            }
            let pid = quads.len() as u32;
            *slot = Some(pid);
            let x0 = cx as u16 * cell_step;
            let y0 = cy as u16 * cell_step;
            quads.push((x0, y0, x0 + cell_step, y0 + cell_step, 0i16, SurfaceTag::Walkable));
        }
    }

    let mut nm = build_navmesh_with_quads(rx, ry, &quads);
    let mut links = 0usize;
    for cx in 0..cols {
        for cy in 0..rows {
            let Some(pid) = pid_map[cx][cy] else { continue };
            let base = nm.poly_vert_offsets[pid as usize] as usize;
            // Edges match vertex winding: 0=(x0,y0)->(x1,y0), 1=(x1,y0)->(x1,y1),
            // 2=(x1,y1)->(x0,y1), 3=(x0,y1)->(x0,y0).
            if cy > 0
                && let Some(nbr) = pid_map[cx][cy - 1]
            {
                nm.poly_neighbors[base] = nbr;
                links += 1;
            }
            if cx + 1 < cols
                && let Some(nbr) = pid_map[cx + 1][cy]
            {
                nm.poly_neighbors[base + 1] = nbr;
                links += 1;
            }
            if cy + 1 < rows
                && let Some(nbr) = pid_map[cx][cy + 1]
            {
                nm.poly_neighbors[base + 2] = nbr;
                links += 1;
            }
            if cx > 0
                && let Some(nbr) = pid_map[cx - 1][cy]
            {
                nm.poly_neighbors[base + 3] = nbr;
                links += 1;
            }
        }
    }
    nm.neighbor_links = links;
    let bytes = build_region_bytes(rx, ry, tris, Some(nm));
    Arc::new(L2g2Region::from_bytes(&bytes).expect("decode grid l2g2 region"))
}

fn vertical_door_plane(x: f64, y0: f64, y1: f64, min_z: f64, max_z: f64) -> CastleBarriers {
    CastleBarriers {
        bounds: [x - 4.0, y0 - 4.0, min_z, x + 4.0, y1 + 4.0, max_z],
        doors: vec![CastleDoorPlane {
            pos_x: x,
            pos_y: (y0 + y1) * 0.5,
            pos_z: (min_z + max_z) * 0.5,
            tx: 0.0,
            ty: 1.0,
            nx: 1.0,
            ny: 0.0,
            min_z,
            max_z,
            min_along: y0,
            max_along: y1,
            plane: x,
        }],
    }
}

#[test]
fn l2g2_find_path_detours_around_closed_dynamic_door_and_blocks_when_sealed() {
    // 3x3 ring of 256u quads (`cell_step = 16` * `cs = 16`), center cell (1,1) open hole:
    //   north corridor: (0,0)-(1,0)-(2,0), center y=128
    //   south corridor: (0,2)-(1,2)-(2,2), center y=640
    let region = build_connected_grid_region(20, 18, 3, 3, 16, &[(1, 1)]);
    let mut backend = L2g2Backend::new();
    backend.register_shared_region(20, 18, region);

    let mut world = GeodataWorld::new();
    world
        .set_clan_hall_barriers(vec![
            vertical_door_plane(384.0, 0.0, 256.0, -200.0, 200.0),   // bit 0: north door
            vertical_door_plane(384.0, 512.0, 768.0, -200.0, 200.0), // bit 1: south door
        ])
        .expect("register test dynamic doors");

    let start = (128, 384, SERVER_Z_OFFSET.round() as i32);
    let goal = (640, 384, SERVER_Z_OFFSET.round() as i32);
    let assert_no_blocked_segment = |w_ref: &GeodataWorld, path: &[(i32, i32, i32)], barriers: DynamicBarriers<'_>| {
        for w in path.windows(2) {
            let (a, b) = (w[0], w[1]);
            assert!(
                !w_ref.dynamic_barriers_block_segment(
                    f64::from(a.0),
                    f64::from(a.1),
                    f64::from(a.2),
                    f64::from(b.0),
                    f64::from(b.1),
                    f64::from(b.2),
                    barriers,
                    false,
                ),
                "segment {a:?}->{b:?} crossed closed dynamic barrier"
            );
            assert!(
                !w_ref.virtual_obstacles_block_segment(
                    f64::from(a.0),
                    f64::from(a.1),
                    f64::from(b.0),
                    f64::from(b.1),
                ),
                "segment {a:?}->{b:?} crossed virtual obstacle"
            );
        }
    };

    // 1. Both open -> finds path.
    let open = DynamicBarriers {
        garden_closed: false,
        siege_masks: &[],
        clan_hall_closed_mask: 0,
    };
    let p_open = backend
        .find_path(start, goal, 512, &world, open)
        .expect("open corridors must find path");
    assert_eq!(p_open.first().copied(), Some(start));
    assert_eq!(p_open.last().copied(), Some(goal));
    assert_no_blocked_segment(&world, &p_open, open);

    // 2. North door closed (bit 0) -> detours via south corridor (`max y >= 512`).
    let north_closed = DynamicBarriers {
        garden_closed: false,
        siege_masks: &[],
        clan_hall_closed_mask: 1u128 << 0,
    };
    let p_south = backend
        .find_path(start, goal, 512, &world, north_closed)
        .expect("closing north door must detour through open south corridor");
    assert_eq!(p_south.first().copied(), Some(start));
    assert_eq!(p_south.last().copied(), Some(goal));
    assert!(
        p_south.iter().any(|p| p.1 >= 512),
        "expected south detour (y >= 512), got {p_south:?}"
    );
    assert_no_blocked_segment(&world, &p_south, north_closed);

    // 3. South door closed (bit 1) -> detours via north corridor (`min y <= 256`).
    let south_closed = DynamicBarriers {
        garden_closed: false,
        siege_masks: &[],
        clan_hall_closed_mask: 1u128 << 1,
    };
    let p_north = backend
        .find_path(start, goal, 512, &world, south_closed)
        .expect("closing south door must detour through open north corridor");
    assert_eq!(p_north.first().copied(), Some(start));
    assert_eq!(p_north.last().copied(), Some(goal));
    assert!(
        p_north.iter().any(|p| p.1 <= 256),
        "expected north detour (y <= 256), got {p_north:?}"
    );
    assert_no_blocked_segment(&world, &p_north, south_closed);

    // 4. Both doors closed -> completely sealed, returns None.
    let both_closed = DynamicBarriers {
        garden_closed: false,
        siege_masks: &[],
        clan_hall_closed_mask: (1u128 << 0) | (1u128 << 1),
    };
    assert_eq!(
        backend.find_path(start, goal, 512, &world, both_closed),
        None,
        "sealed room with both doors closed must return None"
    );

    // 4b. Stale-barrier / re-open: clearing door mask restores path immediately (no stale cache).
    let p_reopened = backend
        .find_path(start, goal, 512, &world, open)
        .expect("re-opening previously sealed doors must restore valid path");
    assert_eq!(p_reopened.first().copied(), Some(start));
    assert_eq!(p_reopened.last().copied(), Some(goal));
    assert_no_blocked_segment(&world, &p_reopened, open);

    // 4c. Mixed multi-door corridor: Garden of Eva door seals south while clan-hall door seals north.
    world
        .set_garden_of_eva_doors(vec![[380.0, 512.0, -200.0, 388.0, 768.0, 200.0]])
        .expect("register GoE south door");
    let mixed_sealed = DynamicBarriers {
        garden_closed: true,
        siege_masks: &[],
        clan_hall_closed_mask: 1u128 << 0,
    };
    assert_eq!(
        backend.find_path(start, goal, 512, &world, mixed_sealed),
        None,
        "mixed clan-hall north + GoE south closed must seal both corridors"
    );
    let goe_only = DynamicBarriers {
        garden_closed: true,
        siege_masks: &[],
        clan_hall_closed_mask: 0,
    };
    let p_mixed_detour = backend
        .find_path(start, goal, 512, &world, goe_only)
        .expect("GoE closed south must detour via open north corridor");
    assert!(
        p_mixed_detour.iter().any(|p| p.1 <= 256),
        "expected north detour when GoE seals south, got {p_mixed_detour:?}"
    );
    assert_no_blocked_segment(&world, &p_mixed_detour, goe_only);

    // 5. Virtual obstacle blocking north corridor while both doors are open -> detours south.
    world
        .set_region_obstacles(
            20,
            18,
            vec![ObstacleShape::Circle {
                x: 384.0,
                y: 128.0,
                r_sq: 120.0 * 120.0,
            }],
        )
        .expect("register north virtual obstacle");
    let p_obs = backend
        .find_path(start, goal, 512, &world, open)
        .expect("virtual obstacle on north corridor must detour south");
    assert!(p_obs.iter().any(|p| p.1 >= 512), "expected south detour, got {p_obs:?}");
    assert_no_blocked_segment(&world, &p_obs, open);
    world.clear_obstacles();
}

#[test]
fn l2g2_find_path_avoids_static_border_wall_at_seam() {
    let build_with_optional_border_wall = |rx: u8, ry: u8, wall_at_max_x: bool| -> Arc<L2g2Region> {
        let ox = ((i32::from(rx) - 20) * 32_768) as f32;
        let oy = ((i32::from(ry) - 18) * 32_768) as f32;
        let mut tris = quad_tris(ox, oy, ox + 32_768.0, oy + 32_768.0, 0.0).to_vec();
        if wall_at_max_x {
            // Solid static wall right along the shared border x=32768 blocking y=12000..20000.
            let wx = ox + 32_768.0;
            tris.push([[wx, 12_000.0, -50.0], [wx, 20_000.0, -50.0], [wx, 20_000.0, 200.0]]);
            tris.push([[wx, 12_000.0, -50.0], [wx, 20_000.0, 200.0], [wx, 12_000.0, 200.0]]);
        }
        let mut quads = Vec::new();
        let mut pid_map = [[0u32; 2]; 2];
        for (cx, col) in pid_map.iter_mut().enumerate() {
            for (cy, slot) in col.iter_mut().enumerate() {
                *slot = quads.len() as u32;
                let x0 = cx as u16 * 1024;
                let y0 = cy as u16 * 1024;
                quads.push((x0, y0, x0 + 1024, y0 + 1024, 0i16, SurfaceTag::Walkable));
            }
        }
        let mut nm = build_navmesh_with_quads(rx, ry, &quads);
        let mut links = 0usize;
        for cx in 0..2 {
            for cy in 0..2 {
                let pid = pid_map[cx][cy];
                let base = nm.poly_vert_offsets[pid as usize] as usize;
                if cy > 0 {
                    nm.poly_neighbors[base] = pid_map[cx][cy - 1];
                    links += 1;
                }
                if cx + 1 < 2 {
                    nm.poly_neighbors[base + 1] = pid_map[cx + 1][cy];
                    links += 1;
                }
                if cy + 1 < 2 {
                    nm.poly_neighbors[base + 2] = pid_map[cx][cy + 1];
                    links += 1;
                }
                if cx > 0 {
                    nm.poly_neighbors[base + 3] = pid_map[cx - 1][cy];
                    links += 1;
                }
            }
        }
        nm.neighbor_links = links;
        Arc::new(L2g2Region::from_bytes(&build_region_bytes(rx, ry, tris, Some(nm))).unwrap())
    };

    let mut backend = L2g2Backend::new();
    backend.register_shared_region(20, 18, build_with_optional_border_wall(20, 18, true));
    backend.register_shared_region(21, 18, build_with_optional_border_wall(21, 18, false));
    let world = GeodataWorld::new();
    let z = SERVER_Z_OFFSET.round() as i32;
    let path = backend
        .find_path((16_384, 16_384, z), (49_152, 16_384, z), 2_048, &world, empty_barriers())
        .expect("must detour around static border wall via open seam section");
    assert_eq!(path.first().copied(), Some((16_384, 16_384, z)));
    assert_eq!(path.last().copied(), Some((49_152, 16_384, z)));
    // Every segment crossing x=32768 must avoid the static wall span y=12000..20000.
    let mut crossed_seam = false;
    for w in path.windows(2) {
        let (a, b) = (w[0], w[1]);
        if (a.0 < 32_768 && b.0 >= 32_768) || (b.0 < 32_768 && a.0 >= 32_768) {
            crossed_seam = true;
            let t = f64::from(32_768 - a.0) / f64::from(b.0 - a.0);
            let y_cross = f64::from(a.1) + f64::from(b.1 - a.1) * t;
            assert!(
                !(12_000.0..=20_000.0).contains(&y_cross),
                "seam crossing y={y_cross} penetrated static border wall: {a:?}->{b:?}"
            );
        }
    }
    assert!(crossed_seam, "expected path to cross x=32768 seam: {path:?}");
}

#[test]
fn l2g2_find_path_multi_region_three_regions_and_missing_middle_detour() {
    // Full 32,768u regions built as 2x2 grids (`cell_step = 1024`, `cs = 16` -> 16,384u per quad).
    let mut backend = L2g2Backend::new();
    let r20_18 = build_connected_grid_region(20, 18, 2, 2, 1024, &[]);
    let r21_18 = build_connected_grid_region(21, 18, 2, 2, 1024, &[]);
    let r22_18 = build_connected_grid_region(22, 18, 2, 2, 1024, &[]);
    backend.register_shared_region(20, 18, r20_18);
    backend.register_shared_region(22, 18, r22_18);

    let mut world = GeodataWorld::new();
    let z = SERVER_Z_OFFSET.round() as i32;
    let start = (16_384, 16_384, z);
    let goal = (81_920, 16_384, z);

    // 1. Missing middle region `(21,18)` with no alternate corridor must return None.
    assert_eq!(
        backend.find_path(start, goal, 2_048, &world, empty_barriers()),
        None,
        "missing middle region with no alternate route must return None"
    );

    // 2. Three collinear regions `(20,18) -> (21,18) -> (22,18)` with a barrier blocking
    //    the straight-line shortcut inside `(21,18)` so stitching & detouring must run.
    backend.register_shared_region(21, 18, r21_18);
    world
        .set_clan_hall_barriers(vec![vertical_door_plane(
            49_152.0, 12_000.0, 20_000.0, -200.0, 200.0,
        )])
        .expect("register middle region barrier");
    let closed_mid = DynamicBarriers {
        garden_closed: false,
        siege_masks: &[],
        clan_hall_closed_mask: 1u128 << 0,
    };
    let path_3 = backend
        .find_path(start, goal, 2_048, &world, closed_mid)
        .expect("3-region path must stitch and detour around middle-region barrier");
    assert_eq!(path_3.first().copied(), Some(start));
    assert_eq!(path_3.last().copied(), Some(goal));
    assert!(path_3.iter().any(|p| p.0 < 32_768), "must include 20_18");
    assert!(
        path_3.iter().any(|p| (32_768..65_536).contains(&p.0)),
        "must traverse middle region 21_18, got {path_3:?}"
    );
    assert!(path_3.iter().any(|p| p.0 >= 65_536), "must include 22_18");
    for w in path_3.windows(2) {
        let (a, b) = (w[0], w[1]);
        assert!(
            !world.dynamic_barriers_block_segment(
                f64::from(a.0),
                f64::from(a.1),
                f64::from(a.2),
                f64::from(b.0),
                f64::from(b.1),
                f64::from(b.2),
                closed_mid,
                false,
            ),
            "3-region segment {a:?}->{b:?} crossed closed barrier"
        );
    }

    // 3. Remove `(21,18)` and add southern bypass `(20,19) -> (21,19) -> (22,19)`:
    //    must detour across 5 loaded regions!
    let mut bypass = L2g2Backend::new();
    for (rx, ry) in [(20, 18), (20, 19), (21, 19), (22, 19), (22, 18)] {
        bypass.register_shared_region(rx, ry, build_connected_grid_region(rx as u8, ry as u8, 2, 2, 1024, &[]));
    }
    let path_5 = bypass
        .find_path(start, goal, 4_096, &GeodataWorld::new(), empty_barriers())
        .expect("5-region bypass around missing (21,18) must find path");
    assert_eq!(path_5.first().copied(), Some(start));
    assert_eq!(path_5.last().copied(), Some(goal));
    assert!(
        path_5.iter().any(|p| p.1 >= 32_768),
        "bypass must enter southern row (y >= 32768), got {path_5:?}"
    );
    assert!(
        !path_5
            .iter()
            .any(|p| (32_768..65_536).contains(&p.0) && p.1 < 32_768),
        "bypass must not pass through missing (21,18): {path_5:?}"
    );

    // 4. Bounded guards: `max_nodes = 0` and hop count beyond `MAX_MULTI_REGION_HOPS` (`8`) return None.
    assert_eq!(
        bypass.find_path(start, goal, 0, &GeodataWorld::new(), empty_barriers()),
        None
    );
    let mut far = L2g2Backend::new();
    for rx in 20..=29u8 {
        far.register_shared_region(i32::from(rx), 18, build_connected_grid_region(rx, 18, 2, 2, 1024, &[]));
    }
    let mut far_world = GeodataWorld::new();
    far_world
        .set_clan_hall_barriers(vec![vertical_door_plane(
            5.0 * 32_768.0 + 16_384.0,
            12_000.0,
            20_000.0,
            -200.0,
            200.0,
        )])
        .expect("register far barrier");
    let far_closed = DynamicBarriers {
        garden_closed: false,
        siege_masks: &[],
        clan_hall_closed_mask: 1u128 << 0,
    };
    assert_eq!(
        far.find_path(
            (16_384, 16_384, z),
            (9 * 32_768 + 16_384, 16_384, z),
            4_096,
            &far_world,
            far_closed,
        ),
        None,
        "10-region stitched path must be rejected by MAX_MULTI_REGION_HOPS (8)"
    );
}

#[test]
fn l2g2_find_path_respects_goal_radius_and_goal_z_tolerance() {
    let mut backend = L2g2Backend::new();
    backend.register_shared_region(
        20,
        18,
        build_connected_grid_region(20, 18, 2, 2, 32, &[]),
    );
    let world = GeodataWorld::new();
    let z = SERVER_Z_OFFSET.round() as i32;
    let start = (128, 128, z);

    // Goal is 100u off-mesh (mesh covers 0..1024); tight goal_radius rejects it.
    assert_eq!(
        backend.find_path_with_goal(start, (1_124, 128, z), 2_048, 16.0, 128.0, &world, empty_barriers()),
        None
    );
    // Goal is on-mesh XY but 200u above; tight goal_z_tolerance rejects it.
    assert_eq!(
        backend.find_path_with_goal(start, (512, 512, z + 200), 2_048, 48.0, 16.0, &world, empty_barriers()),
        None
    );
    // Wide goal_radius accepts off-mesh goal by snapping to a walkable polygon inside 200u.
    let snapped = backend
        .find_path_with_goal(start, (1_124, 128, z), 2_048, 200.0, 128.0, &world, empty_barriers())
        .expect("wide goal_radius must snap onto walkable mesh within 200u");
    let end = *snapped.last().expect("non-empty path");
    let dist_xy = ((end.0 - 1_124) as f64).hypot((end.1 - 128) as f64);
    assert!(dist_xy <= 200.5, "endpoint {end:?} exceeded goal_radius=200 (dist={dist_xy})");
    assert!((end.2 - z).abs() <= 128, "endpoint Z {end:?} exceeded goal_z_tolerance=128");
}

#[test]
fn l2g2_walk_straight_floating_clamps_from_and_to_to_surface() {
    let mut backend = L2g2Backend::new();
    backend.register_shared_region(
        20,
        18,
        build_connected_grid_region(20, 18, 2, 2, 32, &[]),
    );
    let world = GeodataWorld::new();
    let (ok, end) = backend.walk_straight_floating_end(
        (128, 128, 300),
        (512, 128, 300),
        Some(120.0),
        &world,
        empty_barriers(),
    );
    assert!(ok, "open air/water trace clamped to surface=120 must succeed");
    assert_eq!(end, (512, 128, 120), "must clamp cleanly with zero +-26u drift");
    let (blocked_ok, stop) = backend.walk_straight_floating_end(
        (128, 128, 300),
        (128, 128, 300),
        Some(120.0),
        &world,
        empty_barriers(),
    );
    assert!(blocked_ok);
    assert_eq!(stop, (128, 128, 120), "zero-length floating move must still clamp Z to surface");
}

#[test]
fn l2g2_walk_straight_floating_clears_sloped_floor_under_surface_and_blocks_wall() {
    // Sloping seabed rising +8u in the middle (x=256, raw_z=-92) between start (-100) and end (-100),
    // plus a solid wall blocking x=700 (raw_z=-200..200).
    let tris = vec![
        [[0.0f32, 0.0, -100.0], [256.0, 0.0, -92.0], [256.0, 1024.0, -92.0]],
        [[0.0, 0.0, -100.0], [256.0, 1024.0, -92.0], [0.0, 1024.0, -100.0]],
        [[256.0, 0.0, -92.0], [512.0, 0.0, -100.0], [512.0, 1024.0, -100.0]],
        [[256.0, 0.0, -92.0], [512.0, 1024.0, -100.0], [256.0, 1024.0, -92.0]],
        [[700.0, 0.0, -200.0], [700.0, 1024.0, -200.0], [700.0, 1024.0, 200.0]],
        [[700.0, 0.0, -200.0], [700.0, 1024.0, 200.0], [700.0, 0.0, 200.0]],
    ];
    let bytes = build_region_bytes(20, 18, tris, None);
    let region = Arc::new(L2g2Region::from_bytes(&bytes).expect("decode sloped floor l2g2"));
    let mut backend = L2g2Backend::new();
    backend.register_shared_region(20, 18, region);
    let world = GeodataWorld::new();
    let sz = (SERVER_Z_OFFSET - 100.0).round() as i32;
    let surf = f64::from(SERVER_Z_OFFSET - 50.0);

    // Swimming with surface_height lifts raycast to chest height and clears the +8u seabed bump.
    let (ok, end) = backend.walk_straight_floating_end(
        (64, 512, sz),
        (480, 512, sz),
        Some(surf),
        &world,
        empty_barriers(),
    );
    assert!(ok, "swimming trace must clear +8u seabed bump, got end={end:?}");
    assert_eq!(end, (480, 512, sz));

    // Solid wall at x=700 must still block swimming strictly!
    let (wall_ok, wall_stop) = backend.walk_straight_floating_end(
        (480, 512, sz),
        (800, 512, sz),
        Some(surf),
        &world,
        empty_barriers(),
    );
    assert!(!wall_ok, "solid wall must still block swimming");
    assert!(wall_stop.0 < 700, "stop must precede wall at x=700, got {wall_stop:?}");
    assert_eq!(wall_stop.2, sz, "stop Z must remain in feet coordinates (no +probe_h jump)");
}

fn build_region_bytes_with_water(
    rx: u8,
    ry: u8,
    tris: Vec<[[f32; 3]; 3]>,
    navmesh: Option<NavMeshData>,
    water: Option<WaterVolumesData>,
) -> Vec<u8> {
    let mut vertices = Vec::with_capacity(tris.len() * 3);
    let mut indices = Vec::with_capacity(tris.len());
    let mut min_b = [f32::INFINITY; 3];
    let mut max_b = [f32::NEG_INFINITY; 3];
    for tri in tris {
        let base = vertices.len() as u32;
        for p in tri {
            for a in 0..3 {
                min_b[a] = min_b[a].min(p[a]);
                max_b[a] = max_b[a].max(p[a]);
            }
            vertices.push(p);
        }
        indices.push([base, base + 1, base + 2]);
    }
    let root = BvhNodeF32 {
        min: min_b,
        max: max_b,
        first_or_right: 0,
        count: indices.len() as u32,
    };
    let (scale, inv_scale) = BvhData::compute_region_scaling(min_b, max_b);
    let bvh = BvhData {
        origin_min: min_b,
        aabb_max: max_b,
        scale,
        inv_scale,
        max_quant_error_ue2: 0.0,
        max_depth: 1,
        nodes: BvhNodes::F32(vec![root]),
        vertices: BvhVertices::F32(vertices),
        indices,
        tri_meta: None,
        raw_vertex_count: 0,
    };
    let mut bvh_payload = Vec::new();
    bvh.encode_payload(&mut bvh_payload);
    let mut sections = vec![(SECTION_KIND_STATIC_LOS_BVH, SEC_FLAG_REQUIRED, bvh_payload)];
    if let Some(nm) = navmesh {
        let mut nm_payload = Vec::new();
        nm.encode_payload(&mut nm_payload);
        sections.push((SECTION_KIND_NAVMESH, SEC_FLAG_REQUIRED, nm_payload));
    }
    if let Some(wv) = water {
        let mut wv_payload = Vec::new();
        wv.try_encode_payload(&mut wv_payload).expect("encode rwv1");
        sections.push((SECTION_KIND_WATER_VOLUMES, 0, wv_payload));
    }
    let z_origin = min_b[2].floor() as i32;
    let z_span = (max_b[2] - min_b[2]).ceil().max(1.0) as u32;
    encode_container(
        EncodeHeaderParams {
            schema_major: 1,
            schema_minor: 0,
            rx,
            ry,
            z_frame: ZFrame::RawUe2,
            cs: 16,
            ch: 4,
            max_slope_deg_x100: 4500,
            min_clearance_u: 46,
            z_origin_raw: z_origin,
            z_span_raw: z_span,
        },
        &sections,
    )
}

#[test]
fn l2g2_trace_floating_below_pz_clears_underwater_ridge_and_blocks_higher_or_step1_ridge() {
    let build_ridge_region = |ridge_top_z: f32| -> Arc<L2g2Region> {
        let tris = vec![
            // Flat seabed at raw_z=-200 spanning x=[0, 512].
            [[0.0f32, 0.0, -200.0], [512.0, 0.0, -200.0], [512.0, 1024.0, -200.0]],
            [[0.0, 0.0, -200.0], [512.0, 1024.0, -200.0], [0.0, 1024.0, -200.0]],
            // Gentle upward-sloping seabed bump across x=[32, 80] peaking at -155 (normal.z ~0.73 > 0.5)
            // and returning to -200 at x=128 so initial raycast enters the 16u fallback.
            [[32.0, 0.0, -200.0], [80.0, 0.0, -155.0], [80.0, 1024.0, -155.0]],
            [[32.0, 0.0, -200.0], [80.0, 1024.0, -155.0], [32.0, 1024.0, -200.0]],
            [[80.0, 0.0, -155.0], [128.0, 0.0, -200.0], [128.0, 1024.0, -200.0]],
            [[80.0, 0.0, -155.0], [128.0, 1024.0, -200.0], [80.0, 1024.0, -155.0]],
            // Underwater ridge across x=[200, 260] with flat top at `ridge_top_z` (>32u above -200).
            [[200.0, 0.0, ridge_top_z], [260.0, 0.0, ridge_top_z], [260.0, 1024.0, ridge_top_z]],
            [[200.0, 0.0, ridge_top_z], [260.0, 1024.0, ridge_top_z], [200.0, 1024.0, ridge_top_z]],
            [[200.0, 0.0, -200.0], [200.0, 1024.0, -200.0], [200.0, 1024.0, ridge_top_z]],
            [[200.0, 0.0, -200.0], [200.0, 1024.0, ridge_top_z], [200.0, 0.0, ridge_top_z]],
        ];
        Arc::new(L2g2Region::from_bytes(&build_region_bytes(20, 18, tris, None)).unwrap())
    };

    let world = GeodataWorld::new();
    let start_z = (SERVER_Z_OFFSET - 200.0).round() as i32;
    let end_z = (SERVER_Z_OFFSET - 80.0).round() as i32;
    let surf = f64::from(SERVER_Z_OFFSET - 50.0);

    // 1. Ridge at raw_z=-150 (+50u > FLOATING_MAX_CLIMB=32u above seabed -200) sits below
    //    the ascending swimmer's ray Z at x=192 (-133.3 raw), so `below_pz` lets it clear.
    let mut pass_backend = L2g2Backend::new();
    pass_backend.register_shared_region(20, 18, build_ridge_region(-150.0));
    let (ok, end) = pass_backend.walk_straight_floating_end(
        (32, 512, start_z),
        (320, 512, end_z),
        Some(surf),
        &world,
        empty_barriers(),
    );
    assert!(ok, "ascending underwater ray must clear >32u ridge below ray Z, got stop={end:?}");
    assert_eq!(end, (320, 512, end_z));

    // 2. Ridge at raw_z=-120 (above swimmer ray Z -133.3 at x=192, still below surface -50)
    //    MUST stay blocked strictly.
    let mut block_backend = L2g2Backend::new();
    block_backend.register_shared_region(20, 18, build_ridge_region(-120.0));
    let (blocked_ok, blocked_stop) = block_backend.walk_straight_floating_end(
        (32, 512, start_z),
        (320, 512, end_z),
        Some(surf),
        &world,
        empty_barriers(),
    );
    assert!(!blocked_ok, "ridge rising above ascending swimmer ray Z must block");
    assert!(
        blocked_stop.0 < 208,
        "expected stop before blocking ridge at x=200, got {blocked_stop:?}"
    );

    // 3. Step-1 guard (`below_pz == None` on i == 1): ascending ray starting at -200
    //    hitting a +50u upward-normal ridge shelf (-150) at x=44.8 (step i=1 samples x=48)
    //    must stay blocked, matching `geodata_old` (`lib.rs:2219-2220`).
    let step1_tris = vec![
        [[0.0f32, 0.0, -200.0], [512.0, 0.0, -200.0], [512.0, 1024.0, -200.0]],
        [[0.0, 0.0, -200.0], [512.0, 1024.0, -200.0], [0.0, 1024.0, -200.0]],
        // Flat +50u ridge shelf starting at x=42 (crossed by ray at x=44.8 with normal.z=+1,
        // sampled on step i=1 at x=48) at raw_z=-150 (< target_z=-140, > start_base+32=-168).
        [[42.0, 0.0, -150.0], [80.0, 0.0, -150.0], [80.0, 1024.0, -150.0]],
        [[42.0, 0.0, -150.0], [80.0, 1024.0, -150.0], [42.0, 1024.0, -150.0]],
    ];
    let step1_region =
        Arc::new(L2g2Region::from_bytes(&build_region_bytes(20, 18, step1_tris, None)).unwrap());
    let p0 = [32.0, 512.0, SERVER_Z_OFFSET - 200.0];
    let p1 = [64.0, 512.0, SERVER_Z_OFFSET - 80.0];
    let step1_stop = L2g2Backend::trace_floating_region_server(
        &step1_region,
        p0,
        p1,
        Some(surf),
        2.0,
    );
    assert!(
        step1_stop.is_some(),
        "step-1 >32u ridge must remain blocked when below_pz is None"
    );
    assert!(
        step1_stop.unwrap().0 < 48,
        "expected step-1 stop before x=48, got {step1_stop:?}"
    );
}

#[test]
fn l2g2_stand_point_walkable_water_negative_controls_and_off_mesh_recovery() {
    let mut tris = Vec::new();
    // Walkable ground slab x=[0, 1024], y=[0, 1024], raw_z=0.
    tris.extend(quad_tris(0.0, 0.0, 1024.0, 1024.0, 0.0));
    // Non-water DetachedFlat slab x=[256, 512], y=[256, 512], raw_z=150 (no NavMesh poly).
    tris.extend(quad_tris(256.0, 256.0, 512.0, 512.0, 150.0));
    // Steep wall/cliff at x=600, y=[0, 400], raw_z=[0, 200] separating off-mesh point (620, 200)
    // from walkable ground on the left side (x < 600).
    tris.push([[600.0, 0.0, 0.0], [600.0, 400.0, 0.0], [600.0, 400.0, 200.0]]);
    tris.push([[600.0, 0.0, 0.0], [600.0, 400.0, 200.0], [600.0, 0.0, 200.0]]);
    // Seabed slab under RWV1 water volume x=[1024, 2048], y=[0, 1024], raw_z=-200 (no NavMesh poly).
    tris.extend(quad_tris(1024.0, 0.0, 2048.0, 1024.0, -200.0));

    // NavMesh has ONLY walkable ground on x=[0, 512] (leaving x=[512, 1024] off-mesh for recovery tests)
    // and excludes the y=[256, 512] high DetachedFlat slab by staying at raw_z=0.
    let nm = build_navmesh_with_quads(
        20,
        18,
        &[
            (0, 0, 32, 64, 0, SurfaceTag::Walkable),
        ],
    );
    let water = WaterVolumesData {
        rx: 20,
        ry: 18,
        flags: 0,
        volumes: vec![WaterVolumeRecord {
            min: [1024.0, 0.0, -300.0],
            max: [2048.0, 1024.0, -50.0],
            kind: WaterKind::Unknown,
            shape: WaterVolumeShape::ConvexPrism {
                z_ref: -50.0,
                slope_x: 0.0,
                slope_y: 0.0,
                verts_xy: vec![
                    [1024.0, 0.0],
                    [2048.0, 0.0],
                    [2048.0, 1024.0],
                    [1024.0, 1024.0],
                ],
            },
        }],
    };
    let region = Arc::new(
        L2g2Region::from_bytes(&build_region_bytes_with_water(20, 18, tris, Some(nm), Some(water)))
            .expect("decode region with water"),
    );
    let mut backend = L2g2Backend::new();
    backend.register_shared_region(20, 18, region);
    let mut world = GeodataWorld::new();
    let sz = |raw_z: f32| (raw_z + SERVER_Z_OFFSET).round() as i32;

    // Walkable ground allowed.
    assert_eq!(backend.stand_point_walkable(128, 128, sz(0.0), 128, &world), Some(true));
    // Non-water DetachedFlat rejected even with max_z_diff = u32::MAX.
    assert_eq!(backend.stand_point_walkable(384, 384, sz(150.0), 128, &world), Some(false));
    assert_eq!(backend.stand_point_walkable(384, 384, sz(150.0), u32::MAX, &world), Some(false));
    // Inside RWV1 water volume allowed with u32::MAX even over non-NavMesh seabed.
    assert_eq!(backend.stand_point_walkable(1500, 512, sz(-100.0), u32::MAX, &world), Some(true));
    assert_eq!(backend.stand_point_walkable(1500, 512, sz(-50.0), u32::MAX, &world), Some(true));
    // Above RWV1 surface (+10u) remains rejected here (callers clamp surface-band clicks first).
    assert_eq!(backend.stand_point_walkable(1500, 512, sz(-40.0), u32::MAX, &world), Some(false));

    // Off-mesh recovery refuses blinking across a solid BVH wall at x=600.
    assert_eq!(
        backend.recover_off_mesh(620, 200, sz(0.0), &world, empty_barriers()),
        None,
        "off-mesh recovery must not blink across static BVH wall"
    );

    // Off-mesh recovery at (560, 700) (open corridor, no wall between x=560 and NavMesh edge x=512)
    // succeeds when door is open and refuses when a closed dynamic door stands at x=540.
    world
        .set_clan_hall_barriers(vec![vertical_door_plane(540.0, 500.0, 900.0, -100.0, 200.0)])
        .expect("register recovery test door");
    let open = DynamicBarriers {
        garden_closed: false,
        siege_masks: &[],
        clan_hall_closed_mask: 0,
    };
    let closed = DynamicBarriers {
        garden_closed: false,
        siege_masks: &[],
        clan_hall_closed_mask: 1u128 << 0,
    };
    let recovered = backend.recover_off_mesh(560, 700, sz(0.0), &world, open);
    assert!(recovered.is_some(), "open corridor off-mesh point must recover onto NavMesh");
    assert!(recovered.unwrap().0 <= 512, "recovered X must land inside NavMesh, got {recovered:?}");
    assert_eq!(
        backend.recover_off_mesh(560, 700, sz(0.0), &world, closed),
        None,
        "off-mesh recovery must refuse blinking across closed dynamic door"
    );

    // Virtual obstacle inside RWV1 water volume still blocks stand_point_walkable.
    world
        .set_region_obstacles(
            20,
            18,
            vec![ObstacleShape::Circle {
                x: 1500.0,
                y: 512.0,
                r_sq: 32.0 * 32.0,
            }],
        )
        .expect("register water virtual obstacle");
    assert_eq!(backend.stand_point_walkable(1500, 512, sz(-100.0), u32::MAX, &world), Some(false));
}

#[test]
fn real_sample_17_25_bowed_terrain_stand_point_walkable() {
    let Some(dir) = sample_dir() else {
        eprintln!("skipping real_sample_17_25_bowed_terrain_stand_point_walkable: L2G2_SAMPLE_DIR not set");
        return;
    };
    let r17 = Arc::new(L2g2Region::from_file(dir.join("17_25.l2g2")).expect("load 17_25.l2g2"));
    let mut backend = L2g2Backend::new();
    backend.register_shared_region(17, 25, r17);
    let world = GeodataWorld::new();
    let server_z = (-3_581.0 + SERVER_Z_OFFSET).round() as i32; // -3_555 (raw -3_580.861 + 26u)
    assert_eq!(backend.floor_z(-88_839, 240_956, server_z), Some(-3_555));
    assert_eq!(
        backend.stand_point_walkable(-88_839, 240_956, server_z, 128, &world),
        Some(true),
        "zxc poly #5614 bowed terrain interior must be stand_point_walkable at server_z={server_z}"
    );
}
