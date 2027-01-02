#![forbid(unsafe_code)]

//! W3-2 hybrid regression, unit, and env-gated `17_25.l2g2` micro-benchmark tests
//! covering signed `normal[2]` underside rejection, `RDM1` detail-mesh radius
//! queries, `LiquidStatus` hysteresis and eyes-vs-feet rules, `forward_dock_probe_server`,
//! zero-alloc `PM_SlideMove`, 3D wyvern flight checks, `RWV1` water-skim clamping,
//! honest `RNM1` sky-occlusion checks, and downward ground-Z raycasting.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use l2_geodata_core::{
    CastleBarriers, DRY_GROUND_ABOVE_WATER_MAX_Z, DismountOutcome, DynamicBarriers,
    GeodataWorld, L2g2Backend, L2g2Region, LiquidStatus, ObstacleShape,
    SUBMERGE_EYE_ENTER_OFFSET_U, SUBMERGE_EYE_EXIT_OFFSET_U, SWIM_DEPTH_ENTER_U,
    SWIM_DEPTH_EXIT_U, SlideTraceHit, WYVERN_CAPSULE_RADIUS_U, WYVERN_DISMOUNT_RAY_MAX_DROP_U,
    WYVERN_MIN_FLY_CEILING_U, WYVERN_SLIDE_BACKOFF, WYVERN_SLIDE_SKIN_FRAC,
    WYVERN_WATER_SKIM_CLEARANCE_U, WaterColumn, WyvernDenyReason, castle_door_plane_from_geometry,
    classify_liquid_status, clip_velocity, head_height_for_size, pm_slide_move,
};
use l2g2_core::{
    BvhData, BvhNodeF32, BvhNodes, BvhVertices, EncodeHeaderParams, NO_POLY_NEIGHBOR,
    NavMeshData, NavMeshDetail, NavVertex, POLY_FLAG_SKY_OCCLUDED, PolyDetailInput, PolyMeta,
    RNM1_FLAG_HAS_SKY_OCCLUDED, SEC_FLAG_REQUIRED, SECTION_KIND_NAVMESH,
    SECTION_KIND_NAVMESH_DETAIL, SECTION_KIND_STATIC_LOS_BVH, SECTION_KIND_WATER_VOLUMES,
    SERVER_Z_OFFSET, SurfaceTag, WATER_FLAG_HAS_KIND, WaterKind, WaterVolumeRecord,
    WaterVolumeShape, WaterVolumesData, ZFrame, crc32, encode_container,
};

fn empty_barriers() -> DynamicBarriers<'static> {
    DynamicBarriers {
        garden_closed: false,
        siege_masks: &[],
        clan_hall_closed_mask: 0,
    }
}

/// CCW upward-facing quad (`normal = [0, 0, +1]`).
fn quad_up(x0: f32, y0: f32, x1: f32, y1: f32, z: f32) -> [[[f32; 3]; 3]; 2] {
    [
        [[x0, y0, z], [x1, y0, z], [x1, y1, z]],
        [[x0, y0, z], [x1, y1, z], [x0, y1, z]],
    ]
}

/// CW downward-facing underside quad (`normal = [0, 0, -1]`).
fn quad_down(x0: f32, y0: f32, x1: f32, y1: f32, z: f32) -> [[[f32; 3]; 3]; 2] {
    [
        [[x0, y0, z], [x1, y1, z], [x1, y0, z]],
        [[x0, y0, z], [x0, y1, z], [x1, y1, z]],
    ]
}

/// Builds a sloped upward-facing quad rising from `z0` at `x0` to `z1` at `x1`.
fn quad_slope_x_up(x0: f32, x1: f32, y0: f32, y1: f32, z0: f32, z1: f32) -> [[[f32; 3]; 3]; 2] {
    [
        [[x0, y0, z0], [x1, y0, z1], [x1, y1, z1]],
        [[x0, y0, z0], [x1, y1, z1], [x0, y1, z0]],
    ]
}

fn build_navmesh(
    rx: u8,
    ry: u8,
    flags: u8,
    quads: &[(u16, u16, u16, u16, i16, SurfaceTag, u8)],
) -> NavMeshData {
    let mut vertices = Vec::with_capacity(quads.len() * 4);
    let mut poly_vert_offsets = vec![0u32];
    let mut poly_verts = Vec::with_capacity(quads.len() * 4);
    let mut poly_neighbors = Vec::with_capacity(quads.len() * 4);
    let mut poly_meta = Vec::with_capacity(quads.len());
    let mut spatial_polys = Vec::with_capacity(quads.len());

    for (idx, &(x0, y0, x1, y1, z, tag, pflags)) in quads.iter().enumerate() {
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
            flags: pflags,
            band_id: 0,
        });
        spatial_polys.push(idx as u32);
    }

    NavMeshData {
        rx,
        ry,
        cs: 16,
        ch: 4,
        flags,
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

fn build_region_full(
    rx: u8,
    ry: u8,
    tris: Vec<[[f32; 3]; 3]>,
    navmesh: Option<NavMeshData>,
    detail_polys: Option<&[Option<PolyDetailInput>]>,
    water: Option<WaterVolumesData>,
) -> Arc<L2g2Region> {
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
        max_b = [512.0, 512.0, 512.0];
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
        let rnm1_crc = crc32(&nm_payload);
        let poly_count = nm.poly_count() as u32;
        sections.push((SECTION_KIND_NAVMESH, SEC_FLAG_REQUIRED, nm_payload));
        if let Some(polys) = detail_polys {
            let detail = NavMeshDetail::build_from_polys(poly_count, rnm1_crc, 1.0, 1.0, polys)
                .expect("build RDM1");
            let mut detail_payload = Vec::new();
            detail.encode_payload(&mut detail_payload);
            sections.push((SECTION_KIND_NAVMESH_DETAIL, 0, detail_payload));
        }
    }
    if let Some(wv) = water {
        let mut wv_payload = Vec::new();
        wv.encode_payload(&mut wv_payload);
        sections.push((SECTION_KIND_WATER_VOLUMES, 0, wv_payload));
    }

    let z_origin = min_b[2].floor() as i32;
    let z_span = (max_b[2] - min_b[2]).ceil().max(1.0) as u32;
    let bytes = encode_container(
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
    );
    Arc::new(L2g2Region::from_bytes(&bytes).expect("decode synthetic l2g2"))
}

fn make_water_box(
    rx: u8,
    ry: u8,
    xy: [f32; 4],
    z_range: [f32; 2],
    kind: WaterKind,
    with_kind_flag: bool,
) -> WaterVolumesData {
    let [x0, y0, x1, y1] = xy;
    let [bot_raw, surf_raw] = z_range;
    let flags = if with_kind_flag { WATER_FLAG_HAS_KIND } else { 0 };
    WaterVolumesData {
        rx,
        ry,
        flags,
        volumes: vec![WaterVolumeRecord {
            min: [x0, y0, bot_raw],
            max: [x1, y1, surf_raw],
            kind,
            shape: WaterVolumeShape::ConvexPrism {
                z_ref: surf_raw,
                slope_x: 0.0,
                slope_y: 0.0,
                verts_xy: vec![[x0, y0], [x1, y0], [x1, y1], [x0, y1]],
            },
        }],
    }
}

fn sz(raw: f32) -> i32 {
    (raw + SERVER_Z_OFFSET).round() as i32
}

#[test]
fn underside_normal_blocks_strictly_in_floating_and_seam_checks() {
    // 1. Direct initial ray (`:1042`) hitting a downward-facing underside (`normal[2] == -1.0`)
    //    must NOT be treated as a walkable sloping seabed.
    let mut tris = Vec::new();
    tris.extend_from_slice(&quad_down(150.0, 0.0, 320.0, 512.0, 50.0));
    tris.extend_from_slice(&quad_up(0.0, 0.0, 512.0, 512.0, 0.0));
    let reg = build_region_full(20, 18, tris, None, None, None);
    let stop = L2g2Backend::trace_floating_region_server(
        &reg,
        [100.0, 100.0, sz(20.0) as f32],
        [400.0, 100.0, sz(80.0) as f32],
        Some(f64::from(sz(150.0))),
        10.0,
    );
    assert!(stop.is_some(), "underside (normal[2] < -0.5) must block initial ray");

    // 2. Step-follow ray (`:1094`): gentle upward seabed triggers fallback, then
    //    step ray hits an overhead downward-facing underside slab and MUST block.
    let mut step_tris = Vec::new();
    step_tris.extend_from_slice(&quad_slope_x_up(80.0, 160.0, 0.0, 512.0, 0.0, 30.0));
    step_tris.extend_from_slice(&quad_up(160.0, 0.0, 512.0, 512.0, 30.0));
    step_tris.extend_from_slice(&quad_down(200.0, 0.0, 320.0, 512.0, 38.0));
    step_tris.extend_from_slice(&quad_up(0.0, 0.0, 80.0, 512.0, 0.0));
    let step_reg = build_region_full(20, 18, step_tris, None, None, None);
    let step_stop = L2g2Backend::trace_floating_region_server(
        &step_reg,
        [50.0, 100.0, sz(0.0) as f32],
        [360.0, 100.0, sz(45.0) as f32],
        Some(f64::from(sz(150.0))),
        10.0,
    );
    assert!(step_stop.is_some(), "underside must block terrain-follow step ray");

    // 3. Cross-region seam overlap checks (`:1214` and `:1236`): place each downward-facing
    //    underside strictly inside the neighbor's half of the `+-1.5u` overlap band so only
    //    the forward (`:1214`) or backward (`:1236`) seam probe hits it.
    // `walk_straight_floating_end` uses `probe_h = (46.0 * 0.5).clamp(4.0, 23.0) = 23.0`.
    let seam_x = 32_768.0_f32;
    let mut r0_tris = Vec::new();
    r0_tris.extend_from_slice(&quad_up(seam_x - 512.0, 0.0, seam_x, 512.0, 0.0));
    r0_tris.extend_from_slice(&quad_down(seam_x + 0.2, 0.0, seam_x + 1.4, 512.0, 73.2));
    let mut r1_tris = Vec::new();
    r1_tris.extend_from_slice(&quad_up(seam_x, 0.0, seam_x + 512.0, 512.0, 0.0));
    r1_tris.extend_from_slice(&quad_down(seam_x - 1.4, 0.0, seam_x - 0.2, 512.0, 72.8));
    let r0 = build_region_full(20, 18, r0_tris, None, None, None);
    let r1 = build_region_full(21, 18, r1_tris, None, None, None);

    let mut b_forward = L2g2Backend::new();
    b_forward.register_shared_region(20, 18, r0);
    b_forward.register_shared_region(
        21,
        18,
        build_region_full(
            21,
            18,
            quad_up(seam_x, 0.0, seam_x + 512.0, 512.0, 0.0).to_vec(),
            None,
            None,
            None,
        ),
    );
    let world = GeodataWorld::new();
    let (ok_fwd, _) = b_forward.walk_straight_floating_end(
        (seam_x as i32 - 200, 100, sz(0.0)),
        (seam_x as i32 + 200, 100, sz(100.0)),
        Some(f64::from(sz(150.0))),
        &world,
        empty_barriers(),
    );
    assert!(!ok_fwd, "forward seam overlap must block on underside normal[2] < -0.5");

    let mut b_back = L2g2Backend::new();
    b_back.register_shared_region(
        20,
        18,
        build_region_full(
            20,
            18,
            quad_up(seam_x - 512.0, 0.0, seam_x, 512.0, 0.0).to_vec(),
            None,
            None,
            None,
        ),
    );
    b_back.register_shared_region(21, 18, r1);
    let (ok_back, _) = b_back.walk_straight_floating_end(
        (seam_x as i32 - 200, 100, sz(0.0)),
        (seam_x as i32 + 200, 100, sz(100.0)),
        Some(f64::from(sz(150.0))),
        &world,
        empty_barriers(),
    );
    assert!(!ok_back, "backward seam overlap must block on underside normal[2] < -0.5");
}

#[test]
fn collect_polys_with_detail_updates_returned_z() {
    // Coarse NavMesh poly at raw z = 0, RDM1 detail height elevated to raw z = 24.
    let nm = build_navmesh(
        20,
        18,
        0,
        &[(0, 0, 32, 32, 0, SurfaceTag::Walkable, 0)],
    );
    let detail_poly = PolyDetailInput {
        vertices: vec![
            [0.0, 0.0, 24.0],
            [512.0, 0.0, 24.0],
            [512.0, 512.0, 24.0],
            [0.0, 512.0, 24.0],
        ],
        triangles: vec![[0, 1, 2], [0, 2, 3]],
        force_exact_f32: true,
    };
    let mut tris = Vec::new();
    tris.extend_from_slice(&quad_up(0.0, 0.0, 512.0, 512.0, 24.0));
    let reg = build_region_full(20, 18, tris, Some(nm), Some(&[Some(detail_poly)]), None);
    let mut backend = L2g2Backend::new();
    backend.register_shared_region(20, 18, reg);
    let world = GeodataWorld::new();

    // `nearest_walkable_point` falls through to `collect_polys_in_radius_with_detail` when center is off-poly.
    let near = backend
        .nearest_walkable_point(600, 256, sz(24.0), 400.0, &world)
        .expect("should find poly in radius");
    assert_eq!(near.2, sz(24.0), "nearest_walkable_point must return RDM1 detail Z, got {near:?}");

    // `safe_dismount_landing` relocate path uses `collect_polys_in_radius_with_detail`.
    match backend.safe_dismount_landing(600, 256, sz(24.0), 46.0, 400.0, &world) {
        DismountOutcome::Relocate { z, .. } => {
            assert!((z - (24.0 + SERVER_Z_OFFSET)).abs() <= 0.5, "got z={z}");
        }
        other => panic!("expected Relocate with detail Z, got {other:?}"),
    }
}

#[test]
fn water_column_uses_zero_probe_up_and_preserves_water_kind() {
    // Water surface raw z = 100 (server 126), seabed raw z = 60 (depth = 40u -> Wading),
    // dry BVH pier deck raw z = 120 (server 146) directly above water must NOT be grabbed as seabed.
    let mut tris = Vec::new();
    tris.extend_from_slice(&quad_up(0.0, 0.0, 512.0, 512.0, 60.0));
    tris.extend_from_slice(&quad_up(100.0, 100.0, 300.0, 300.0, 120.0));
    let water = make_water_box(20, 18, [0.0, 0.0, 512.0, 512.0], [-200.0, 100.0], WaterKind::River, true);
    let reg = build_region_full(20, 18, tris, None, None, Some(water));
    let mut backend = L2g2Backend::new();
    backend.register_shared_region(20, 18, reg);

    let col = backend
        .water_column_server(200, 200, sz(80.0))
        .expect("inside RWV1 beneath pier");
    assert_eq!(col.water_kind, WaterKind::River);
    assert!((col.surface_server - (100.0 + SERVER_Z_OFFSET)).abs() <= 0.1);
    assert!(
        (col.bed_z_server.expect("seabed") - (60.0 + SERVER_Z_OFFSET)).abs() <= 0.1,
        "max_probe_up=0.0 must hit seabed (60 raw), not dry pier (120 raw): {col:?}"
    );
    assert!((col.depth_u() - 40.0).abs() <= 0.1);
    assert_eq!(
        classify_liquid_status(LiquidStatus::Dry, sz(80.0) as f32, 48.0, Some(col)),
        LiquidStatus::Wading
    );

    // Standing dry on the pier above water must be outside RWV1 -> None -> Dry.
    assert!(backend.water_column_server(200, 200, sz(120.0)).is_none());

    // Legacy RWV1 without WATER_FLAG_HAS_KIND reports WaterKind::Unknown.
    let legacy_water = make_water_box(20, 18, [0.0, 0.0, 512.0, 512.0], [-200.0, 100.0], WaterKind::River, false);
    let legacy_reg = build_region_full(
        20,
        18,
        quad_up(0.0, 0.0, 512.0, 512.0, 0.0).to_vec(),
        None,
        None,
        Some(legacy_water),
    );
    let mut legacy_backend = L2g2Backend::new();
    legacy_backend.register_shared_region(20, 18, legacy_reg);
    let legacy_col = legacy_backend
        .water_column_server(200, 200, sz(50.0))
        .expect("legacy RWV1");
    assert_eq!(legacy_col.water_kind, WaterKind::Unknown);
    assert!((legacy_col.depth_u() - 100.0).abs() <= 0.1);
}

#[test]
fn liquid_status_hysteresis_eyes_vs_feet_and_dry_ground() {
    assert_eq!(SWIM_DEPTH_ENTER_U, 48.0);
    assert_eq!(SWIM_DEPTH_EXIT_U, 42.0);
    const { assert!(SWIM_DEPTH_ENTER_U > SWIM_DEPTH_EXIT_U); }
    assert_eq!(SUBMERGE_EYE_ENTER_OFFSET_U, 0.0);
    assert_eq!(SUBMERGE_EYE_EXIT_OFFSET_U, 4.0);
    assert_eq!(DRY_GROUND_ABOVE_WATER_MAX_Z, 128.0);

    // head_height_for_size clamps [36, 56] and falls back to 48.
    assert_eq!(head_height_for_size(0.0), 48.0);
    assert_eq!(head_height_for_size(f64::NAN), 48.0);
    assert_eq!(head_height_for_size(10.0), 36.0);
    assert_eq!(head_height_for_size(24.0), 48.0);
    assert_eq!(head_height_for_size(40.0), 56.0);

    let col = |bed: Option<f32>| WaterColumn {
        bottom_server: -200.0,
        surface_server: 100.0,
        bed_z_server: bed,
        water_kind: WaterKind::Unknown,
    };

    // Enter > exit depth hysteresis (`48.0 > 42.0`).
    assert_eq!(classify_liquid_status(LiquidStatus::Dry, 52.0, 48.0, Some(col(Some(52.0)))), LiquidStatus::Wading);
    assert_eq!(classify_liquid_status(LiquidStatus::Wading, 52.0, 48.0, Some(col(Some(51.9)))), LiquidStatus::SurfaceSwim);
    assert_eq!(classify_liquid_status(LiquidStatus::SurfaceSwim, 55.0, 48.0, Some(col(Some(55.0)))), LiquidStatus::SurfaceSwim);
    assert_eq!(classify_liquid_status(LiquidStatus::SurfaceSwim, 58.0, 48.0, Some(col(Some(58.0)))), LiquidStatus::Wading);

    // Eyes-vs-feet hysteresis (`0.0` enter, `+4.0` exit).
    let deep = Some(col(Some(-100.0)));
    assert_eq!(classify_liquid_status(LiquidStatus::SurfaceSwim, 52.0, 48.0, deep), LiquidStatus::SurfaceSwim);
    assert_eq!(classify_liquid_status(LiquidStatus::SurfaceSwim, 51.9, 48.0, deep), LiquidStatus::Submerged);
    assert_eq!(classify_liquid_status(LiquidStatus::Submerged, 56.0, 48.0, deep), LiquidStatus::Submerged);
    assert_eq!(classify_liquid_status(LiquidStatus::Submerged, 56.1, 48.0, deep), LiquidStatus::SurfaceSwim);

    // Dry ground strictly above water surface (within 128u) stays Dry.
    assert_eq!(classify_liquid_status(LiquidStatus::Submerged, 90.0, 48.0, Some(col(Some(126.0)))), LiquidStatus::Dry);
    // Feet above water surface stays Dry.
    assert_eq!(classify_liquid_status(LiquidStatus::SurfaceSwim, 100.5, 48.0, deep), LiquidStatus::Dry);
    // Non-finite depth safely returns 0.0.
    assert_eq!(col(Some(f32::NAN)).depth_u(), 0.0);
    assert!(LiquidStatus::SurfaceSwim.is_swimming() && !LiquidStatus::SurfaceSwim.is_submerged());
    assert!(LiquidStatus::Wading.is_wet() && LiquidStatus::Wading.is_wading() && !LiquidStatus::Wading.is_swimming());
}

#[test]
fn forward_dock_probe_steps_onto_dry_pier_and_rejects_walls() {
    let mut tris = Vec::new();
    // Seabed raw z = -100, water surface raw z = 0, walkable dry dock at x >= 220 raw z = 20.
    tris.extend_from_slice(&quad_up(0.0, 0.0, 512.0, 512.0, -100.0));
    tris.extend_from_slice(&quad_up(220.0, 0.0, 512.0, 512.0, 20.0));
    let nm = build_navmesh(20, 18, 0, &[(14, 0, 32, 32, 20, SurfaceTag::Walkable, 0)]);
    let water = make_water_box(20, 18, [0.0, 0.0, 219.0, 512.0], [-100.0, 0.0], WaterKind::Sea, true);
    let reg = build_region_full(20, 18, tris, Some(nm), None, Some(water));
    let mut backend = L2g2Backend::new();
    backend.register_shared_region(20, 18, reg);

    let dock = backend
        .forward_dock_probe_server((190, 256, sz(-20.0)), (260, 256, sz(20.0)), 64.0)
        .expect("should find dock step");
    assert!(dock.0 >= 220 && dock.2 == sz(20.0), "got {dock:?}");
    assert!(backend.forward_dock_probe_server((190, 256, sz(-20.0)), (190, 300, sz(-20.0)), 64.0).is_none());
}

/// Helper: ray/sphere hit distance against an analytic plane `(point, unit_normal)`.
fn sweep_plane(
    start: [f32; 3],
    end: [f32; 3],
    radius: f32,
    plane_pt: [f32; 3],
    n: [f32; 3],
) -> Option<SlideTraceHit> {
    let d0 = (start[0] - plane_pt[0]) * n[0]
        + (start[1] - plane_pt[1]) * n[1]
        + (start[2] - plane_pt[2]) * n[2]
        - radius;
    let d1 = (end[0] - plane_pt[0]) * n[0]
        + (end[1] - plane_pt[1]) * n[1]
        + (end[2] - plane_pt[2]) * n[2]
        - radius;
    if d0 < -1e-4 {
        return Some(SlideTraceHit {
            t: 0.0,
            normal: n,
            initial_overlap: true,
            is_water_skim: false,
        });
    }
    if d1 < d0 && d1 < 0.0 {
        let t = (d0 / (d0 - d1)).clamp(0.0, 1.0);
        return Some(SlideTraceHit {
            t,
            normal: n,
            initial_overlap: false,
            is_water_skim: false,
        });
    }
    None
}

fn earliest_plane_hit(
    start: [f32; 3],
    end: [f32; 3],
    radius: f32,
    planes: &[([f32; 3], [f32; 3])],
) -> Option<SlideTraceHit> {
    let mut best: Option<SlideTraceHit> = None;
    for &(pt, n) in planes {
        if let Some(h) = sweep_plane(start, end, radius, pt, n)
            && best.is_none_or(|b| h.t < b.t)
        {
            best = Some(h);
        }
    }
    best
}

#[test]
fn pm_slide_move_exact_backoff_skin_crease_and_wedge() {
    assert_eq!(WYVERN_SLIDE_BACKOFF, 1.0);
    assert_eq!(WYVERN_SLIDE_SKIN_FRAC, 0.1);
    assert_eq!(WYVERN_CAPSULE_RADIUS_U, 30.0);
    assert_eq!(
        clip_velocity([100.0, 50.0, 0.0], [-1.0, 0.0, 0.0], WYVERN_SLIDE_BACKOFF),
        [0.0, 50.0, 0.0]
    );

    // 1. Single wall clip with radius=30, skin=3.0 (stops at x = 100 - 30 - 3 = 67).
    let wall = [([100.0, 0.0, 0.0], [-1.0, 0.0, 0.0])];
    let r1 = pm_slide_move([0.0, 0.0, 0.0], [200.0, 200.0, 0.0], 30.0, |a, b| {
        earliest_plane_hit(a, b, 30.0, &wall)
    });
    assert!(r1.blocked && r1.bumped_planes == 1 && r1.denied_reason.is_none());
    assert!((r1.end[0] - 67.0).abs() < 1e-3, "got {:?}", r1.end);
    assert!((r1.end[1] - 200.0).abs() < 1e-3, "got {:?}", r1.end);

    // 2. Two-plane acute crease with vertical climb: slides strictly along normalize(n0 x n1) = [0,0,1].
    let inv = std::f32::consts::FRAC_1_SQRT_2;
    let acute_corner = [
        ([100.0, 0.0, 0.0], [-1.0, 0.0, 0.0]),
        ([0.0, 100.0, 0.0], [inv, -inv, 0.0]),
    ];
    let r2 = pm_slide_move([50.0, 50.0, 0.0], [180.0, 220.0, 100.0], 0.0, |a, b| {
        earliest_plane_hit(a, b, 0.0, &acute_corner)
    });
    assert!(r2.blocked && r2.bumped_planes == 2);
    assert!(r2.end[2] > 50.0, "must slide vertically along 2-plane crease: {r2:?}");
    assert!(r2.end[0] <= 100.0 + 1e-3);

    // 3. Three-plane wedge (two walls + ceiling): stops dead with bumped_planes == 3.
    let wedge = [
        ([100.0, 0.0, 0.0], [-1.0, 0.0, 0.0]),
        ([0.0, 100.0, 0.0], [inv, -inv, 0.0]),
        ([0.0, 0.0, 40.0], [0.0, 0.0, -1.0]),
    ];
    let r3 = pm_slide_move([50.0, 50.0, 10.0], [180.0, 220.0, 100.0], 0.0, |a, b| {
        earliest_plane_hit(a, b, 0.0, &wedge)
    });
    assert!(r3.blocked && r3.bumped_planes == 3, "got {r3:?}");
    assert!(r3.end[2] <= 40.0 + 1e-3);

    // 4. Initial-overlap guard stops without advancing into plane.
    let r4 = pm_slide_move([80.0, 0.0, 0.0], [200.0, 0.0, 0.0], 30.0, |a, b| {
        earliest_plane_hit(a, b, 30.0, &wall)
    });
    assert!(r4.blocked);
    assert!((r4.end[0] - 80.0).abs() < 1e-3, "initial overlap must not penetrate: {r4:?}");

    // 5. Invalid input returns InvalidInput.
    let r5 = pm_slide_move([0.0; 3], [10.0, 0.0, 0.0], -1.0, |_, _| None);
    assert_eq!(r5.denied_reason, Some(WyvernDenyReason::InvalidInput));
}

#[test]
fn wyvern_backend_barriers_missing_region_water_skim_sky_and_ground_ray() {
    // Ground floor raw z=0, vertical wall at x=300 raw z=0..400, low ceiling over [400..500] at raw z=120,
    // dry bridge deck at x=[0..250], y=[350..480], raw z=180 above RWV1 water (surface raw z=150).
    let mut tris = Vec::new();
    tris.extend_from_slice(&quad_up(0.0, 0.0, 512.0, 512.0, 0.0));
    // Wall facing -X at x=300.
    tris.push([[300.0, 0.0, 0.0], [300.0, 0.0, 400.0], [300.0, 260.0, 400.0]]);
    tris.push([[300.0, 0.0, 0.0], [300.0, 260.0, 400.0], [300.0, 260.0, 0.0]]);
    // Ceiling underside over x=[350..500], y=[350..500] at raw z=120.
    tris.extend_from_slice(&quad_down(350.0, 350.0, 500.0, 500.0, 120.0));
    // Dry bridge deck above water at raw z=180.
    tris.extend_from_slice(&quad_up(20.0, 350.0, 200.0, 480.0, 180.0));

    // Sky-occluded poly at x=[0..128], y=[0..128], raw z=0; open poly at [128..256].
    let nm = build_navmesh(
        20,
        18,
        RNM1_FLAG_HAS_SKY_OCCLUDED,
        &[
            (0, 0, 8, 8, 0, SurfaceTag::Walkable, POLY_FLAG_SKY_OCCLUDED),
            (8, 0, 16, 8, 0, SurfaceTag::Walkable, 0),
        ],
    );
    let water = make_water_box(20, 18, [0.0, 320.0, 300.0, 512.0], [-100.0, 150.0], WaterKind::Lake, true);
    let reg = build_region_full(20, 18, tris, Some(nm), None, Some(water));

    let mut backend = L2g2Backend::new();
    backend.set_fail_closed_missing_regions(true);
    backend.register_shared_region(20, 18, reg);

    let mut world = GeodataWorld::new();
    // Closed siege door at x=150, y=[100..220], server z=[0..200].
    let door = castle_door_plane_from_geometry(
        150.0,
        160.0,
        100.0,
        [148.0, 100.0, 0.0, 152.0, 220.0, 200.0],
        None,
        false,
    )
    .expect("door plane");
    world
        .set_siege_castles(vec![CastleBarriers {
            bounds: [148.0, 100.0, 0.0, 152.0, 220.0, 200.0],
            doors: vec![door],
        }])
        .unwrap();
    // 2D virtual obstacle (no Z bounds) must NOT block airborne flight.
    world
        .set_region_obstacles(
            20,
            18,
            vec![ObstacleShape::Circle { x: 100.0, y: 160.0, r_sq: 400.0 }],
        )
        .unwrap();
    let closed_door = DynamicBarriers {
        garden_closed: false,
        siege_masks: &[1],
        clan_hall_closed_mask: 0,
    };

    // Low flight through closed door is blocked with DynamicBarrier.
    let low = backend.slide_move_wyvern_server((80, 160, 100), (200, 160, 100), WYVERN_CAPSULE_RADIUS_U, &world, closed_door);
    assert_eq!(low.denied_reason, Some(WyvernDenyReason::DynamicBarrier));

    // High flight over closed door AND over 2D virtual obstacle clears completely.
    let high = backend.slide_move_wyvern_server((80, 160, 300), (200, 160, 300), WYVERN_CAPSULE_RADIUS_U, &world, closed_door);
    assert!(!high.blocked && high.denied_reason.is_none());
    assert!((high.end[0] - 200.0).abs() < 1e-2);

    // Missing starting or crossed region fails closed.
    let miss_start = backend.slide_move_wyvern_server((-500, 160, 300), (-400, 160, 300), WYVERN_CAPSULE_RADIUS_U, &world, empty_barriers());
    assert_eq!(miss_start.denied_reason, Some(WyvernDenyReason::MissingRegion));
    let miss_cross = backend.slide_move_wyvern_server((100, 160, 300), (-100, 160, 300), WYVERN_CAPSULE_RADIUS_U, &world, empty_barriers());
    assert_eq!(miss_cross.denied_reason, Some(WyvernDenyReason::MissingRegion));

    // RWV1 water-skim guard: descending toward water clips above surface + radius.max(8) + skin.
    let surf_s = 150.0 + SERVER_Z_OFFSET;
    let skim = backend.slide_move_wyvern_server(
        (250, 400, surf_s as i32 + 60),
        (250, 450, surf_s as i32 - 50),
        WYVERN_CAPSULE_RADIUS_U,
        &world,
        empty_barriers(),
    );
    assert!(skim.blocked && skim.hit_water_skim && skim.denied_reason.is_none());
    assert!(
        skim.end[2] >= surf_s + WYVERN_CAPSULE_RADIUS_U.max(WYVERN_WATER_SKIM_CLEARANCE_U) - 0.1,
        "must skim above water: {skim:?} (surf={surf_s})"
    );
    // Starting underwater is denied.
    let sub = backend.slide_move_wyvern_server(
        (250, 400, surf_s as i32 - 20),
        (250, 450, surf_s as i32 - 20),
        WYVERN_CAPSULE_RADIUS_U,
        &world,
        empty_barriers(),
    );
    assert_eq!(sub.denied_reason, Some(WyvernDenyReason::WaterSubmerged));
    // Hovering above dry bridge deck (raw z=180) over water (raw z=150) is NOT deflected.
    let bridge = backend.slide_move_wyvern_server(
        (100, 400, sz(205.0)),
        (150, 400, sz(195.0)),
        WYVERN_CAPSULE_RADIUS_U,
        &world,
        empty_barriers(),
    );
    assert!(!bridge.hit_water_skim, "dry bridge deck must suppress water-skim: {bridge:?}");

    // `is_sky_occluded_server` and `can_fly_at_server`.
    assert_eq!(backend.is_sky_occluded_server(64, 64, sz(0.0)), Some(true));
    assert!(!backend.can_fly_at_server(64, 64, sz(0.0)));
    assert_eq!(backend.is_sky_occluded_server(192, 64, sz(0.0)), Some(false));
    assert!(backend.can_fly_at_server(192, 64, sz(0.0)));
    // High above occluded poly (> 128u): honest None -> allowed.
    assert_eq!(backend.is_sky_occluded_server(64, 64, sz(300.0)), None);
    assert!(backend.can_fly_at_server(64, 64, sz(300.0)));
    // Low ceiling within WYVERN_MIN_FLY_CEILING_U (160u) blocks flight.
    assert_eq!(WYVERN_MIN_FLY_CEILING_U, 160.0);
    assert!(!backend.can_fly_at_server(400, 400, sz(20.0)));
    assert!(backend.can_fly_at_server(400, 400, sz(200.0)));
    // Missing region fails closed when enabled.
    assert!(!backend.can_fly_at_server(-500, 64, sz(200.0)));

    // `ground_z_raycast_server` accepts upward floor and rejects underside.
    let (gz, gn) = backend
        .ground_z_raycast_server(100, 100, sz(200.0), WYVERN_DISMOUNT_RAY_MAX_DROP_U)
        .expect("upward floor");
    assert!((gz - SERVER_Z_OFFSET).abs() < 0.1 && gn[2] > 0.5);
    assert!(
        backend.ground_z_raycast_server(400, 400, sz(130.0), 30.0).is_none(),
        "underside normal[2] < -0.5 must be rejected by ground_z_raycast_server"
    );
    // `sphere_cast_server` hits wall cleanly and checks closed door in 3D.
    assert!(backend.sphere_cast_server([80.0, 160.0, 100.0], [200.0, 160.0, 100.0], 30.0, &world, closed_door).is_some());
    assert!(backend.sphere_cast_server([80.0, 160.0, 300.0], [200.0, 160.0, 300.0], 30.0, &world, closed_door).is_none());
}

#[test]
fn bench_wyvern_flight_step_17_25_pilot_v5() {
    let path = std::env::var("L2G2_BENCH_17_25")
        .ok()
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("L2G2_SAMPLE_DIR")
                .ok()
                .map(|dir| PathBuf::from(dir).join("17_25.l2g2"))
        });
    let Some(path) = path else {
        eprintln!("skipping 17_25 wyvern bench: set L2G2_BENCH_17_25 or L2G2_SAMPLE_DIR");
        return;
    };
    if !path.is_file() {
        eprintln!("skipping 17_25 wyvern bench: {} not found", path.display());
        return;
    }
    let bytes = std::fs::read(&path).expect("read 17_25.l2g2");
    let region = Arc::new(L2g2Region::from_bytes(&bytes).expect("decode 17_25.l2g2"));
    let mut backend = L2g2Backend::new();
    backend.register_shared_region(17, 25, region);
    let world = GeodataWorld::new();
    let barriers = empty_barriers();

    let steps = [
        ((-84_984, 240_328, sz(-2800.0)), (-84_784, 240_328, sz(-2800.0))),
        ((-84_760, 240_808, sz(-3200.0)), (-84_560, 240_850, sz(-3220.0))),
        ((-84_200, 241_500, sz(-3400.0)), (-84_000, 241_500, sz(-3450.0))),
        ((-83_000, 242_000, sz(-2500.0)), (-82_800, 242_120, sz(-2500.0))),
    ];
    let iters = 1000usize;
    let mut samples_ns = Vec::with_capacity(iters);
    // Warmup.
    for i in 0..32 {
        let (a, b) = steps[i % steps.len()];
        let _ = backend.slide_move_wyvern_server(a, b, WYVERN_CAPSULE_RADIUS_U, &world, barriers);
    }
    for i in 0..iters {
        let (a, b) = steps[i % steps.len()];
        let t0 = Instant::now();
        let res = backend.slide_move_wyvern_server(a, b, WYVERN_CAPSULE_RADIUS_U, &world, barriers);
        std::hint::black_box(res);
        samples_ns.push(t0.elapsed().as_nanos() as u64);
    }
    samples_ns.sort_unstable();
    let p50_us = samples_ns[iters / 2] as f64 / 1000.0;
    let p95_us = samples_ns[(iters * 95) / 100] as f64 / 1000.0;
    let mean_us = (samples_ns.iter().copied().map(u128::from).sum::<u128>() as f64)
        / (iters as f64 * 1000.0);
    eprintln!(
        "17_25 wyvern slide_move ({iters} iters, release={}): p50={p50_us:.2}us p95={p95_us:.2}us mean={mean_us:.2}us",
        !cfg!(debug_assertions)
    );
    if !cfg!(debug_assertions) {
        assert!(p95_us < 50.0, "expected release p95 < 50us, got {p95_us:.2}us");
    }
}
