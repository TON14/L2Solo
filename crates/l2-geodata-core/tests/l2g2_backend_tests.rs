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
    SECTION_KIND_STATIC_LOS_BVH, ZFrame, encode_container,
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
