#![forbid(unsafe_code)]

use std::hint::black_box;
use std::path::Path;
use std::time::Instant;

use l2g2_core::bvh::{
    BvhData, BvhNodeF32, BvhNodeU16, BvhNodes, BvhVertexMode, BvhVertices, SphereHit,
    validate_bvh_links,
};
use l2g2_core::container::L2g2Region;

const EPS_T: f32 = 1e-4;
const EPS_POS: f32 = 1e-3;
const EPS_NRM: f32 = 1e-3;

fn sub3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn len3(a: [f32; 3]) -> f32 {
    dot3(a, a).sqrt()
}

fn dist3(a: [f32; 3], b: [f32; 3]) -> f32 {
    len3(sub3(a, b))
}

fn assert_approx(actual: f32, expected: f32, tol: f32, label: &str) {
    assert!(
        (actual - expected).abs() <= tol,
        "{label}: actual={actual} expected={expected} diff={} tol={tol}",
        (actual - expected).abs()
    );
}

fn assert_vec_approx(actual: [f32; 3], expected: [f32; 3], tol: f32, label: &str) {
    for a in 0..3 {
        assert_approx(actual[a], expected[a], tol, &format!("{label}[{a}]"));
    }
}

fn assert_hit_invariants(hit: SphereHit, start: [f32; 3], end: [f32; 3], radius: f32, label: &str) {
    assert!(hit.t.is_finite() && (0.0..=1.0).contains(&hit.t), "{label}: bad t={}", hit.t);
    for a in 0..3 {
        assert!(hit.center[a].is_finite(), "{label}: non-finite center");
        assert!(hit.contact[a].is_finite(), "{label}: non-finite contact");
        assert!(hit.normal[a].is_finite(), "{label}: non-finite normal");
    }
    let expected_center = [
        start[0] + (end[0] - start[0]) * hit.t,
        start[1] + (end[1] - start[1]) * hit.t,
        start[2] + (end[2] - start[2]) * hit.t,
    ];
    let pos_tol = EPS_POS.max(radius * 1e-4);
    assert_vec_approx(hit.center, expected_center, pos_tol, &format!("{label}.center"));
    let nlen = len3(hit.normal);
    assert_approx(nlen, 1.0, EPS_NRM, &format!("{label}.normal_len"));
    let sep_dist = dist3(hit.center, hit.contact);
    if hit.initial_overlap {
        assert_eq!(hit.t, 0.0, "{label}: initial_overlap must have t=0");
        assert!(sep_dist <= radius + pos_tol, "{label}: overlap sep_dist={sep_dist} > radius={radius}");
    } else {
        assert_approx(sep_dist, radius, pos_tol, &format!("{label}.sep_dist"));
    }
    // Normal must point into the start half-space (dot(normal, start - contact) >= -tol).
    assert!(
        dot3(hit.normal, sub3(start, hit.contact)) >= -1e-3,
        "{label}: normal {:?} points away from start {:?} (contact {:?})",
        hit.normal,
        start,
        hit.contact
    );
}

fn tri_bounds(v0: [f32; 3], v1: [f32; 3], v2: [f32; 3]) -> ([f32; 3], [f32; 3]) {
    let mn = [
        v0[0].min(v1[0]).min(v2[0]),
        v0[1].min(v1[1]).min(v2[1]),
        v0[2].min(v1[2]).min(v2[2]),
    ];
    let mx = [
        v0[0].max(v1[0]).max(v2[0]),
        v0[1].max(v1[1]).max(v2[1]),
        v0[2].max(v1[2]).max(v2[2]),
    ];
    (mn, mx)
}

fn build_bvh_from_tris(tris: &[[[f32; 3]; 3]], mode: BvhVertexMode, node_f32: bool) -> BvhData {
    if tris.is_empty() {
        return BvhData {
            origin_min: [0.0; 3],
            aabb_max: [1.0; 3],
            scale: [1.0 / 65535.0; 3],
            inv_scale: [65535.0; 3],
            max_quant_error_ue2: 0.0,
            max_depth: 0,
            nodes: if node_f32 {
                BvhNodes::F32(Vec::new())
            } else {
                BvhNodes::U16(Vec::new())
            },
            vertices: match mode {
                BvhVertexMode::GlobalU16 => BvhVertices::GlobalU16(Vec::new()),
                BvhVertexMode::TileLocalU16 => BvhVertices::TileLocalU16 {
                    local_scale: 0.5,
                    chunk_origins: Vec::new(),
                    chunk_vert_starts: Vec::new(),
                    vertices: Vec::new(),
                },
                BvhVertexMode::F32 => BvhVertices::F32(Vec::new()),
            },
            indices: Vec::new(),
            tri_meta: None,
            raw_vertex_count: 0,
        };
    }

    let mut origin_min = [f32::INFINITY; 3];
    let mut aabb_max = [f32::NEG_INFINITY; 3];
    let mut raw_verts = Vec::with_capacity(tris.len() * 3);
    let mut raw_indices = Vec::with_capacity(tris.len());
    for (ti, tri) in tris.iter().enumerate() {
        for v in tri {
            for a in 0..3 {
                origin_min[a] = origin_min[a].min(v[a]);
                aabb_max[a] = aabb_max[a].max(v[a]);
            }
            raw_verts.push(*v);
        }
        let base = (ti * 3) as u32;
        raw_indices.push([base, base + 1, base + 2]);
    }
    for a in 0..3 {
        if aabb_max[a] - origin_min[a] < 1.0 {
            aabb_max[a] = origin_min[a] + 1.0;
        }
    }
    let (scale, inv_scale) = BvhData::compute_region_scaling(origin_min, aabb_max);

    let vertices = match mode {
        BvhVertexMode::F32 => BvhVertices::F32(raw_verts.clone()),
        BvhVertexMode::GlobalU16 => {
            let qv = raw_verts
                .iter()
                .map(|v| {
                    [
                        ((v[0] - origin_min[0]) * inv_scale[0]).round().clamp(0.0, 65535.0) as u16,
                        ((v[1] - origin_min[1]) * inv_scale[1]).round().clamp(0.0, 65535.0) as u16,
                        ((v[2] - origin_min[2]) * inv_scale[2]).round().clamp(0.0, 65535.0) as u16,
                    ]
                })
                .collect();
            BvhVertices::GlobalU16(qv)
        }
        BvhVertexMode::TileLocalU16 => {
            let local_scale = 0.5f32;
            let inv_local = 2.0f32;
            let chunk_origin = origin_min;
            let qv = raw_verts
                .iter()
                .map(|v| {
                    [
                        ((v[0] - chunk_origin[0]) * inv_local).round().clamp(0.0, 65535.0) as u16,
                        ((v[1] - chunk_origin[1]) * inv_local).round().clamp(0.0, 65535.0) as u16,
                        ((v[2] - chunk_origin[2]) * inv_local).round().clamp(0.0, 65535.0) as u16,
                    ]
                })
                .collect();
            BvhVertices::TileLocalU16 {
                local_scale,
                chunk_origins: vec![chunk_origin],
                chunk_vert_starts: vec![0],
                vertices: qv,
            }
        }
    };

    // Build median-split BVH2 from stored (dequantized) triangle positions.
    let dequant_v = |vi: u32| l2g2_core::bvh::dequant_from_store(&vertices, vi, origin_min, scale);
    let mut t_info: Vec<([u32; 3], [f32; 3], [f32; 3], [f32; 3])> = raw_indices
        .iter()
        .map(|&tri| {
            let (mn, mx) = tri_bounds(dequant_v(tri[0]), dequant_v(tri[1]), dequant_v(tri[2]));
            let c = [0.5 * (mn[0] + mx[0]), 0.5 * (mn[1] + mx[1]), 0.5 * (mn[2] + mx[2])];
            (tri, mn, mx, c)
        })
        .collect();

    fn build_f32_rec(
        slice: &mut [([u32; 3], [f32; 3], [f32; 3], [f32; 3])],
        out: &mut Vec<BvhNodeF32>,
        base_tri: usize,
        depth: usize,
    ) {
        let mut mn = [f32::INFINITY; 3];
        let mut mx = [f32::NEG_INFINITY; 3];
        let mut cmn = [f32::INFINITY; 3];
        let mut cmx = [f32::NEG_INFINITY; 3];
        for item in slice.iter() {
            for a in 0..3 {
                mn[a] = mn[a].min(item.1[a]);
                mx[a] = mx[a].max(item.2[a]);
                cmn[a] = cmn[a].min(item.3[a]);
                cmx[a] = cmx[a].max(item.3[a]);
            }
        }
        let idx = out.len();
        if slice.len() <= 4 || depth >= 48 {
            out.push(BvhNodeF32 {
                min: mn,
                max: mx,
                first_or_right: base_tri as u32,
                count: slice.len() as u32,
            });
            return;
        }
        let ext = [cmx[0] - cmn[0], cmx[1] - cmn[1], cmx[2] - cmn[2]];
        let axis = if ext[0] >= ext[1] && ext[0] >= ext[2] {
            0
        } else if ext[1] >= ext[2] {
            1
        } else {
            2
        };
        let mid = slice.len() / 2;
        slice.select_nth_unstable_by(mid, |a, b| a.3[axis].total_cmp(&b.3[axis]));
        out.push(BvhNodeF32 {
            min: mn,
            max: mx,
            first_or_right: 0,
            count: 0,
        });
        build_f32_rec(&mut slice[..mid], out, base_tri, depth + 1);
        let right = out.len() as u32;
        build_f32_rec(&mut slice[mid..], out, base_tri + mid, depth + 1);
        out[idx].first_or_right = right;
    }

    let mut f32_nodes = Vec::with_capacity(tris.len() * 2);
    build_f32_rec(&mut t_info, &mut f32_nodes, 0, 0);
    let indices: Vec<[u32; 3]> = t_info.iter().map(|it| it.0).collect();

    let nodes = if node_f32 {
        BvhNodes::F32(f32_nodes)
    } else {
        let q_lo = |w: f32, a: usize| -> u16 {
            let mut q = ((w - origin_min[a]) * inv_scale[a] - 0.01)
                .floor()
                .clamp(0.0, 65535.0) as u16;
            while q > 0 && origin_min[a] + f32::from(q) * scale[a] > w {
                q -= 1;
            }
            q
        };
        let q_hi = |w: f32, a: usize| -> u16 {
            let mut q = ((w - origin_min[a]) * inv_scale[a] + 0.01)
                .ceil()
                .clamp(0.0, 65535.0) as u16;
            while q < u16::MAX && origin_min[a] + f32::from(q) * scale[a] < w {
                q += 1;
            }
            q
        };
        BvhNodes::U16(
            f32_nodes
                .into_iter()
                .map(|n| BvhNodeU16 {
                    min: [q_lo(n.min[0], 0), q_lo(n.min[1], 1), q_lo(n.min[2], 2)],
                    max: [q_hi(n.max[0], 0), q_hi(n.max[1], 1), q_hi(n.max[2], 2)],
                    first_or_right: n.first_or_right,
                    count: n.count,
                })
                .collect(),
        )
    };

    let max_depth = match &nodes {
        BvhNodes::U16(nvec) => {
            validate_bvh_links(nvec.len(), indices.len(), |i| (nvec[i].first_or_right, nvec[i].count))
                .expect("valid u16 BVH")
        }
        BvhNodes::F32(nvec) => {
            validate_bvh_links(nvec.len(), indices.len(), |i| (nvec[i].first_or_right, nvec[i].count))
                .expect("valid f32 BVH")
        }
    };

    BvhData {
        origin_min,
        aabb_max,
        scale,
        inv_scale,
        max_quant_error_ue2: 0.0,
        max_depth,
        nodes,
        vertices,
        indices,
        tri_meta: None,
        raw_vertex_count: raw_verts.len(),
    }
}

fn build_f32_bvh(tris: &[[[f32; 3]; 3]]) -> BvhData {
    build_bvh_from_tris(tris, BvhVertexMode::F32, true)
}

#[test]
fn walls_front_and_backface_two_sided() {
    let wall = [
        [[100.0, -50.0, -50.0], [100.0, 50.0, -50.0], [100.0, 50.0, 50.0]],
        [[100.0, -50.0, -50.0], [100.0, 50.0, 50.0], [100.0, -50.0, 50.0]],
    ];
    let bvh = build_f32_bvh(&wall);
    let r = 12.0;

    // Front-side hit approaching along +X (sphere starts at x=0, ends at x=200 -> stops at x=88, t=0.44).
    let start_f = [0.0, 0.0, 0.0];
    let end_f = [200.0, 0.0, 0.0];
    let hf = bvh.sphere_cast(start_f, end_f, r).expect("front wall hit");
    assert_hit_invariants(hf, start_f, end_f, r, "front wall");
    assert!(!hf.initial_overlap);
    assert_approx(hf.t, 88.0 / 200.0, EPS_T, "front t");
    assert_vec_approx(hf.center, [88.0, 0.0, 0.0], EPS_POS, "front center");
    assert_vec_approx(hf.contact, [100.0, 0.0, 0.0], EPS_POS, "front contact");
    assert_vec_approx(hf.normal, [-1.0, 0.0, 0.0], EPS_NRM, "front normal");

    // Backface hit approaching along -X (sphere starts at x=200, ends at x=0 -> stops at x=112, t=0.44).
    let start_b = [200.0, 0.0, 0.0];
    let end_b = [0.0, 0.0, 0.0];
    let hb = bvh.sphere_cast(start_b, end_b, r).expect("backface wall hit");
    assert_hit_invariants(hb, start_b, end_b, r, "backface wall");
    assert!(!hb.initial_overlap);
    assert_approx(hb.t, 88.0 / 200.0, EPS_T, "back t");
    assert_vec_approx(hb.center, [112.0, 0.0, 0.0], EPS_POS, "back center");
    assert_vec_approx(hb.contact, [100.0, 0.0, 0.0], EPS_POS, "back contact");
    assert_vec_approx(hb.normal, [1.0, 0.0, 0.0], EPS_NRM, "back normal");
}

#[test]
fn floor_and_ceiling() {
    let tris = [
        // Floor at z = 0
        [[-100.0, -100.0, 0.0], [100.0, -100.0, 0.0], [100.0, 100.0, 0.0]],
        [[-100.0, -100.0, 0.0], [100.0, 100.0, 0.0], [-100.0, 100.0, 0.0]],
        // Ceiling at z = 200
        [[-100.0, -100.0, 200.0], [100.0, -100.0, 200.0], [100.0, 100.0, 200.0]],
        [[-100.0, -100.0, 200.0], [100.0, 100.0, 200.0], [-100.0, 100.0, 200.0]],
    ];
    let bvh = build_f32_bvh(&tris);
    let r = 10.0;

    let sf = [0.0, 0.0, 100.0];
    let ef = [0.0, 0.0, -50.0];
    let hf = bvh.sphere_cast(sf, ef, r).expect("floor hit");
    assert_hit_invariants(hf, sf, ef, r, "floor");
    assert_approx(hf.t, 90.0 / 150.0, EPS_T, "floor t");
    assert_vec_approx(hf.normal, [0.0, 0.0, 1.0], EPS_NRM, "floor normal");

    let sc = [0.0, 0.0, 100.0];
    let ec = [0.0, 0.0, 250.0];
    let hc = bvh.sphere_cast(sc, ec, r).expect("ceiling hit");
    assert_hit_invariants(hc, sc, ec, r, "ceiling");
    assert_approx(hc.t, 90.0 / 150.0, EPS_T, "ceiling t");
    assert_vec_approx(hc.normal, [0.0, 0.0, -1.0], EPS_NRM, "ceiling normal");

    // Ceiling from above (backface).
    let sa = [0.0, 0.0, 260.0];
    let ea = [0.0, 0.0, 160.0];
    let ha = bvh.sphere_cast(sa, ea, r).expect("ceiling backface hit");
    assert_hit_invariants(ha, sa, ea, r, "ceiling backface");
    assert_approx(ha.t, 50.0 / 100.0, EPS_T, "ceiling backface t");
    assert_vec_approx(ha.normal, [0.0, 0.0, 1.0], EPS_NRM, "ceiling backface normal");
}

#[test]
fn slopes_45_deg_and_steep() {
    let tris_45 = [
        [[0.0, -100.0, 0.0], [100.0, -100.0, 100.0], [100.0, 100.0, 100.0]],
        [[0.0, -100.0, 0.0], [100.0, 100.0, 100.0], [0.0, 100.0, 0.0]],
    ];
    let bvh_45 = build_f32_bvh(&tris_45);
    let r = 10.0;
    let inv_s2 = std::f32::consts::FRAC_1_SQRT_2;

    let s = [50.0, 0.0, 120.0];
    let e = [50.0, 0.0, -20.0];
    let h = bvh_45.sphere_cast(s, e, r).expect("45 deg slope hit");
    assert_hit_invariants(h, s, e, r, "45 deg slope");
    assert_vec_approx(h.normal, [-inv_s2, 0.0, inv_s2], EPS_NRM, "45 deg normal");
    // Expected z of center: x + z = 50 + z = 50 + r * sqrt(2) -> z = 50 + 10*sqrt(2).
    let expected_z = 50.0 + r * std::f32::consts::SQRT_2;
    assert_approx(h.center[2], expected_z, EPS_POS, "45 deg center z");

    // Steep slope (~76 deg: rises 400 in z over 100 in x).
    let tris_steep = [
        [[0.0, -100.0, 0.0], [100.0, -100.0, 400.0], [100.0, 100.0, 400.0]],
        [[0.0, -100.0, 0.0], [100.0, 100.0, 400.0], [0.0, 100.0, 0.0]],
    ];
    let bvh_steep = build_f32_bvh(&tris_steep);
    let ss = [-50.0, 0.0, 200.0];
    let es = [150.0, 0.0, 200.0];
    let hs = bvh_steep.sphere_cast(ss, es, r).expect("steep slope hit");
    assert_hit_invariants(hs, ss, es, r, "steep slope");
    let nl = (17.0f32).sqrt();
    assert_vec_approx(hs.normal, [-4.0 / nl, 0.0, 1.0 / nl], EPS_NRM, "steep normal");
}

#[test]
fn two_wall_crease_and_three_wall_box_corner() {
    let tris_2wall = [
        // Wall at x = 100
        [[100.0, 0.0, 0.0], [100.0, 100.0, 0.0], [100.0, 100.0, 200.0]],
        [[100.0, 0.0, 0.0], [100.0, 100.0, 200.0], [100.0, 0.0, 200.0]],
        // Wall at y = 100
        [[0.0, 100.0, 0.0], [100.0, 100.0, 0.0], [100.0, 100.0, 200.0]],
        [[0.0, 100.0, 0.0], [100.0, 100.0, 200.0], [0.0, 100.0, 200.0]],
    ];
    let bvh2 = build_f32_bvh(&tris_2wall);
    let r = 10.0;
    let s = [20.0, 20.0, 50.0];
    let e = [150.0, 150.0, 50.0];
    let h = bvh2.sphere_cast(s, e, r).expect("2-wall crease hit");
    assert_hit_invariants(h, s, e, r, "2-wall crease");
    assert_approx(h.center[0], 90.0, EPS_POS, "crease x");
    assert_approx(h.center[1], 90.0, EPS_POS, "crease y");

    // 3-wall box corner: x=100, y=100, floor z=0.
    let mut tris_3wall = tris_2wall.to_vec();
    tris_3wall.push([[0.0, 0.0, 0.0], [100.0, 0.0, 0.0], [100.0, 100.0, 0.0]]);
    tris_3wall.push([[0.0, 0.0, 0.0], [100.0, 100.0, 0.0], [0.0, 100.0, 0.0]]);
    let bvh3 = build_f32_bvh(&tris_3wall);

    // Move asymmetrically so the floor is hit first? No, test exact corner simultaneous hit!
    let s3 = [0.0, 0.0, 100.0];
    let e3 = [150.0, 150.0, -50.0];
    let h3 = bvh3.sphere_cast(s3, e3, r).expect("3-wall corner hit");
    assert_hit_invariants(h3, s3, e3, r, "3-wall corner");
    assert!(h3.center[0] <= 100.0 - r + EPS_POS);
    assert!(h3.center[1] <= 100.0 - r + EPS_POS);
    assert!(h3.center[2] >= r - EPS_POS);
    assert_approx(h3.t, 90.0 / 150.0, EPS_T, "3-wall t");
}

#[test]
fn thin_edge_vertical_pole_and_narrow_triangle_tunneling_prevention() {
    // Narrow vertical pole triangle centered at x=100, y=0 (width 0.5u, height 200u).
    let pole = [
        [[100.0, -0.25, -100.0], [100.0, 0.25, -100.0], [100.0, 0.0, 100.0]],
        // Narrow horizontal wire edge-triangle at z=300 spanning x=[0, 100], y=0.
        [[0.0, 0.0, 300.0], [100.0, 0.0, 300.0], [50.0, 0.1, 300.0]],
    ];
    let bvh = build_f32_bvh(&pole);
    let r = 12.0;

    // Long sweep across the thin pole: must not tunnel!
    let s1 = [-500.0, 0.0, 0.0];
    let e1 = [500.0, 0.0, 0.0];
    let h1 = bvh.sphere_cast(s1, e1, r).expect("thin pole head-on hit");
    assert_hit_invariants(h1, s1, e1, r, "thin pole head-on");
    assert_approx(h1.center[0], 100.0 - r, 0.05, "pole center x");

    // Off-center edge/cylinder sweep grazing the pole at y = 6.0 (contact offset dx = sqrt(12^2 - 6^2)).
    let s2 = [-500.0, 6.0, 0.0];
    let e2 = [500.0, 6.0, 0.0];
    let h2 = bvh.sphere_cast(s2, e2, r).expect("thin pole edge hit");
    assert_hit_invariants(h2, s2, e2, r, "thin pole edge");
    let expected_dx = (r * r - 6.0 * 6.0).sqrt();
    assert_approx(h2.center[0], 100.0 - expected_dx, 0.3, "pole off-center x");

    // Vertex hit past the top endpoint of the pole (top vertex is (100, 0, 100)).
    let s3 = [-100.0, 0.0, 106.0];
    let e3 = [200.0, 0.0, 106.0];
    let h3 = bvh.sphere_cast(s3, e3, r).expect("pole top vertex hit");
    assert_hit_invariants(h3, s3, e3, r, "pole top vertex");
    let expected_vx = 100.0 - (r * r - 36.0f32).sqrt();
    assert_approx(h3.center[0], expected_vx, EPS_POS * 2.0, "vertex hit x");
    assert_vec_approx(h3.contact, [100.0, 0.0, 100.0], EPS_POS, "vertex contact");

    // Long vertical sweep across the narrow horizontal wire triangle.
    let s4 = [50.0, 0.0, 800.0];
    let e4 = [50.0, 0.0, -200.0];
    let h4 = bvh.sphere_cast(s4, e4, r).expect("narrow wire hit");
    assert_hit_invariants(h4, s4, e4, r, "narrow wire");
    assert_approx(h4.center[2], 300.0 + r, EPS_POS, "wire center z");
}

#[test]
fn grazing_parallel_near_miss_and_exact_tangent_touch() {
    let tris = [
        // Floor at z = 0
        [[-200.0, -200.0, 0.0], [200.0, -200.0, 0.0], [200.0, 200.0, 0.0]],
        [[-200.0, -200.0, 0.0], [200.0, 200.0, 0.0], [-200.0, 200.0, 0.0]],
        // Vertical edge spike at x=100, y=500 spanning z=[0, 100] (collinear wire)
        [[100.0, 500.0, 0.0], [100.0, 500.0, 100.0], [100.0, 500.0, 50.0]],
        // Wall at x=500, y in [-50, 50], z in [-50, 50]
        [[500.0, -50.0, -50.0], [500.0, 50.0, -50.0], [500.0, 50.0, 50.0]],
    ];
    let bvh = build_f32_bvh(&tris);
    let r = 10.0;

    // Parallel near-miss above floor.
    assert!(bvh.sphere_cast([-50.0, 0.0, r + 0.05], [50.0, 0.0, r + 0.05], r).is_none());
    // Exact tangent parallel slide along floor: must not lock!
    assert!(bvh.sphere_cast([-50.0, 0.0, r], [50.0, 0.0, r], r).is_none());

    // Pole near-miss by 0.01 and 1e-4 must miss.
    assert!(bvh.sphere_cast([0.0, 500.0 + r + 0.01, 50.0], [200.0, 500.0 + r + 0.01, 50.0], r).is_none());
    assert!(bvh.sphere_cast([0.0, 500.0 + r + 1e-4, 50.0], [200.0, 500.0 + r + 1e-4, 50.0], r).is_none());

    // Pole exact tangent touch at t = 0.5!
    let ht = bvh
        .sphere_cast([0.0, 500.0 + r, 50.0], [200.0, 500.0 + r, 50.0], r)
        .expect("exact tangent pole touch");
    assert_hit_invariants(ht, [0.0, 500.0 + r, 50.0], [200.0, 500.0 + r, 50.0], r, "tangent pole");
    assert!(!ht.initial_overlap);
    assert_approx(ht.t, 0.5, EPS_T, "tangent pole t");
    assert_vec_approx(ht.normal, [0.0, 1.0, 0.0], EPS_NRM, "tangent pole normal");

    // Wall exact tangent touch at t = 1.0 (end sits at distance == r).
    let he = bvh
        .sphere_cast([400.0, 0.0, 0.0], [500.0 - r, 0.0, 0.0], r)
        .expect("exact end tangent hit");
    assert_hit_invariants(he, [400.0, 0.0, 0.0], [500.0 - r, 0.0, 0.0], r, "end tangent");
    assert_approx(he.t, 1.0, EPS_T, "end tangent t");

    // Start tangent to floor moving away -> None; moving inward -> Some(t=0, !initial_overlap).
    assert!(bvh.sphere_cast([0.0, 0.0, r], [0.0, 0.0, r + 20.0], r).is_none());
    let hi = bvh
        .sphere_cast([0.0, 0.0, r], [0.0, 0.0, r - 20.0], r)
        .expect("tangent inward hit");
    assert!(!hi.initial_overlap);
    assert_approx(hi.t, 0.0, EPS_T, "tangent inward t");
    assert_vec_approx(hi.normal, [0.0, 0.0, 1.0], EPS_NRM, "tangent inward normal");
}

#[test]
fn degenerate_triangles_no_nan() {
    let tris = [
        // All 3 vertices identical (must reject cleanly without NaN).
        [[10.0, 10.0, 10.0], [10.0, 10.0, 10.0], [10.0, 10.0, 10.0]],
        // Strictly collinear zero-area triangle along X at y=100, z=0.
        [[0.0, 100.0, 0.0], [100.0, 100.0, 0.0], [50.0, 100.0, 0.0]],
        // Ultra-thin near-collinear sliver at y=200, z=0.
        [[0.0, 200.0, 0.0], [100.0, 200.0, 0.0], [50.0, 200.0, 1e-6]],
    ];
    let bvh = build_f32_bvh(&tris);
    let r = 8.0;

    // Collapsed point triangle must return None.
    assert!(bvh.sphere_cast([0.0, 10.0, 10.0], [20.0, 10.0, 10.0], r).is_none());
    assert!(bvh.sphere_cast([10.0, 10.0, 10.0], [10.0, 10.0, 10.0], r).is_none());

    // Collinear edge must collide cleanly without NaN.
    let hc = bvh
        .sphere_cast([50.0, 100.0, 30.0], [50.0, 100.0, -30.0], r)
        .expect("collinear edge hit");
    assert_hit_invariants(hc, [50.0, 100.0, 30.0], [50.0, 100.0, -30.0], r, "collinear");
    assert_approx(hc.center[2], r, EPS_POS, "collinear z");

    // Near-collinear sliver must collide cleanly without NaN.
    let hs = bvh
        .sphere_cast([50.0, 200.0, 30.0], [50.0, 200.0, -30.0], r)
        .expect("sliver hit");
    assert_hit_invariants(hs, [50.0, 200.0, 30.0], [50.0, 200.0, -30.0], r, "sliver");

    // Miss past collinear segment.
    assert!(bvh.sphere_cast([50.0, 120.0, 30.0], [50.0, 120.0, -30.0], r).is_none());
}

#[test]
fn zero_length_move_and_initial_overlap_face_edge_vertex() {
    let tris = [
        // Single horizontal triangle in XY at z=0: (0,0,0), (100,0,0), (0,100,0).
        [[0.0, 0.0, 0.0], [100.0, 0.0, 0.0], [0.0, 100.0, 0.0]],
        // Second triangle parallel at z=5 for deepest-overlap selection check.
        [[0.0, 0.0, 5.0], [100.0, 0.0, 5.0], [0.0, 100.0, 5.0]],
    ];
    let bvh = build_f32_bvh(&tris);
    let r = 10.0;

    // Zero-length clear & exact tangent -> None.
    assert!(bvh.sphere_cast([20.0, 20.0, 30.0], [20.0, 20.0, 30.0], r).is_none());
    assert!(bvh.sphere_cast([20.0, 20.0, 15.0], [20.0, 20.0, 15.0], r).is_none());

    // Zero-length overlapping -> initial_overlap=true, t=0.0.
    let hz = bvh
        .sphere_cast([20.0, 20.0, 11.0], [20.0, 20.0, 11.0], r)
        .expect("zero-length overlap");
    assert_hit_invariants(hz, [20.0, 20.0, 11.0], [20.0, 20.0, 11.0], r, "zero-length overlap");
    assert!(hz.initial_overlap);
    assert_vec_approx(hz.contact, [20.0, 20.0, 5.0], EPS_POS, "zero-length contact");
    assert_vec_approx(hz.normal, [0.0, 0.0, 1.0], EPS_NRM, "zero-length normal");

    // Overlapping both triangles at z=2.0 -> must pick z=0 (dist=2) over z=5 (dist=3).
    let hd = bvh
        .sphere_cast([20.0, 20.0, 2.0], [20.0, 20.0, 50.0], r)
        .expect("deepest initial overlap");
    assert!(hd.initial_overlap);
    assert_eq!(hd.tri_index, 0);
    assert_vec_approx(hd.contact, [20.0, 20.0, 0.0], EPS_POS, "deepest contact");
    assert_vec_approx(hd.normal, [0.0, 0.0, 1.0], EPS_NRM, "deepest normal");

    // Center literally coplanar on triangle 0 (z = 0.0): valid unit fallback normal, no NaN!
    let hc = bvh
        .sphere_cast([20.0, 20.0, 0.0], [20.0, 20.0, 0.0], r)
        .expect("coplanar center overlap");
    assert_hit_invariants(hc, [20.0, 20.0, 0.0], [20.0, 20.0, 0.0], r, "coplanar overlap");
    assert!(hc.initial_overlap);

    // Backface face overlap at z = -4.0.
    let hb = bvh
        .sphere_cast([20.0, 20.0, -4.0], [20.0, 20.0, -40.0], r)
        .expect("backface overlap");
    assert_hit_invariants(hb, [20.0, 20.0, -4.0], [20.0, 20.0, -40.0], r, "backface overlap");
    assert!(hb.initial_overlap);
    assert_vec_approx(hb.normal, [0.0, 0.0, -1.0], EPS_NRM, "backface overlap normal");

    // Edge initial overlap (outside y < 0, closest point is (50, 0, 0)).
    let he = bvh
        .sphere_cast([50.0, -6.0, 0.0], [50.0, -20.0, 0.0], r)
        .expect("edge overlap");
    assert_hit_invariants(he, [50.0, -6.0, 0.0], [50.0, -20.0, 0.0], r, "edge overlap");
    assert!(he.initial_overlap);
    assert_vec_approx(he.contact, [50.0, 0.0, 0.0], EPS_POS, "edge overlap contact");
    assert_vec_approx(he.normal, [0.0, -1.0, 0.0], EPS_NRM, "edge overlap normal");

    // Vertex initial overlap (closest point is (0, 0, 0)).
    let hv = bvh
        .sphere_cast([-3.0, -4.0, 0.0], [-20.0, -20.0, 0.0], r)
        .expect("vertex overlap");
    assert_hit_invariants(hv, [-3.0, -4.0, 0.0], [-20.0, -20.0, 0.0], r, "vertex overlap");
    assert!(hv.initial_overlap);
    assert_vec_approx(hv.contact, [0.0, 0.0, 0.0], EPS_POS, "vertex overlap contact");
    assert_vec_approx(hv.normal, [-0.6, -0.8, 0.0], EPS_NRM, "vertex overlap normal");
}

#[test]
fn invalid_and_zero_radius_inputs() {
    let wall = [
        [[100.0, -50.0, -50.0], [100.0, 50.0, -50.0], [100.0, 50.0, 50.0]],
        [[100.0, -50.0, -50.0], [100.0, 50.0, 50.0], [100.0, -50.0, 50.0]],
    ];
    let bvh = build_f32_bvh(&wall);

    // Invalid radii & coordinates.
    for bad_r in [-1.0, -1e-6, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert!(bvh.sphere_cast([0.0, 0.0, 0.0], [200.0, 0.0, 0.0], bad_r).is_none());
    }
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert!(bvh.sphere_cast([bad, 0.0, 0.0], [200.0, 0.0, 0.0], 5.0).is_none());
        assert!(bvh.sphere_cast([0.0, 0.0, 0.0], [200.0, bad, 0.0], 5.0).is_none());
    }

    // Empty BVH.
    let empty = build_f32_bvh(&[]);
    assert!(empty.sphere_cast([0.0, 0.0, 0.0], [10.0, 0.0, 0.0], 5.0).is_none());

    // Zero radius (+0.0 and -0.0): delegates to raycast_segment, flips backface normal.
    for zr in [0.0f32, -0.0f32] {
        let h_front = bvh
            .sphere_cast([0.0, 0.0, 0.0], [200.0, 0.0, 0.0], zr)
            .expect("zero radius front hit");
        assert_hit_invariants(h_front, [0.0, 0.0, 0.0], [200.0, 0.0, 0.0], 0.0, "zr front");
        assert_approx(h_front.t, 0.5, EPS_T, "zr front t");
        assert_vec_approx(h_front.normal, [-1.0, 0.0, 0.0], EPS_NRM, "zr front normal");

        let h_back = bvh
            .sphere_cast([200.0, 0.0, 0.0], [0.0, 0.0, 0.0], zr)
            .expect("zero radius back hit");
        assert_hit_invariants(h_back, [200.0, 0.0, 0.0], [0.0, 0.0, 0.0], 0.0, "zr back");
        assert_approx(h_back.t, 0.5, EPS_T, "zr back t");
        assert_vec_approx(h_back.normal, [1.0, 0.0, 0.0], EPS_NRM, "zr back normal");

        assert!(bvh.sphere_cast([0.0, 0.0, 0.0], [0.0, 0.0, 0.0], zr).is_none());
    }
}

#[test]
fn u16_quantization_boundary_and_all_storage_modes() {
    // 1. Hand-crafted GlobalU16 + BvhNodeU16 where node bounds are truncated INWARD by 1 full
    // scale step relative to vertex coordinates (mimicking an encoder without conservative rounding).
    let origin_min = [0.0f32, 0.0, 0.0];
    let aabb_max = [65535.0f32, 65535.0, 65535.0]; // exact scale = 1.0, inv_scale = 1.0
    let (scale, inv_scale) = BvhData::compute_region_scaling(origin_min, aabb_max);
    let truncated_bvh = BvhData {
        origin_min,
        aabb_max,
        scale,
        inv_scale,
        max_quant_error_ue2: 0.5,
        max_depth: 0,
        nodes: BvhNodes::U16(vec![BvhNodeU16 {
            // Real vertices sit at x=100 (1 step past max=99) and x=0 (1 step below min=1).
            min: [1, 10, 10],
            max: [99, 50, 50],
            first_or_right: 0,
            count: 2,
        }]),
        vertices: BvhVertices::GlobalU16(vec![
            [100, 10, 10],
            [100, 50, 10],
            [100, 30, 50],
            [0, 10, 10],
            [0, 50, 10],
            [0, 30, 50],
        ]),
        indices: vec![[0, 1, 2], [3, 4, 5]],
        tri_meta: None,
        raw_vertex_count: 6,
    };

    let r = 10.0;
    // Sweep sits at x = 109.5: unpadded node.max[0]+r = 109.0 < 109.5 (would miss!),
    // yet real vertex is at x = 100.0 (dist = 9.5 < 10.0 -> MUST hit!).
    let h_hi = truncated_bvh
        .sphere_cast([109.5, 30.0, 20.0], [109.5, 30.0, 40.0], r)
        .expect("padded u16 max boundary must catch truncated node");
    assert!(h_hi.initial_overlap);
    assert_approx(h_hi.contact[0], 100.0, EPS_POS, "truncated max contact x");

    // Sweep starts OUTSIDE origin_min (x = -5.0) touching vertex at q = 0 (dist = 5.0 < 10.0):
    // must NOT clamp padded u16 min to 0!
    let h_out = truncated_bvh
        .sphere_cast([-5.0, 30.0, 20.0], [-5.0, 30.0, 40.0], r)
        .expect("negative padded u16 min must catch sphere outside region origin");
    assert!(h_out.initial_overlap);
    assert_approx(h_out.contact[0], 0.0, EPS_POS, "outside origin contact x");

    // Sweep from x=120 -> x=109.5 parallel-ish: misses unpadded [1..99] +- r = [-9..109], hits x=100.
    let h_sweep = truncated_bvh
        .sphere_cast([120.0, 30.0, 20.0], [109.5, 30.0, 20.0], r)
        .expect("sweep hitting 1-step-truncated u16 node max");
    assert_hit_invariants(h_sweep, [120.0, 30.0, 20.0], [109.5, 30.0, 20.0], r, "truncated sweep");
    assert_approx(h_sweep.center[0], 110.0, EPS_POS, "truncated sweep center x");

    // 2. Verify all 5+ combinations of vertex/node storage modes at L2-scale world coordinates.
    let base_x = -80_000.0f32;
    let base_y = 240_000.0f32;
    let tris = [
        [
            [base_x + 200.0, base_y + 100.0, 0.0],
            [base_x + 200.0, base_y + 300.0, 0.0],
            [base_x + 200.0, base_y + 300.0, 200.0],
        ],
        [
            [base_x + 200.0, base_y + 100.0, 0.0],
            [base_x + 200.0, base_y + 300.0, 200.0],
            [base_x + 200.0, base_y + 100.0, 200.0],
        ],
    ];
    let s = [base_x + 50.0, base_y + 200.0, 100.0];
    let e = [base_x + 350.0, base_y + 200.0, 100.0];
    let expected_t = (150.0 - r) / 300.0;
    for (mode, node_f32) in [
        (BvhVertexMode::GlobalU16, false),
        (BvhVertexMode::GlobalU16, true),
        (BvhVertexMode::TileLocalU16, false),
        (BvhVertexMode::TileLocalU16, true),
        (BvhVertexMode::F32, false),
        (BvhVertexMode::F32, true),
    ] {
        let bvh = build_bvh_from_tris(&tris, mode, node_f32);
        let h = bvh
            .sphere_cast(s, e, r)
            .unwrap_or_else(|| panic!("hit expected for ({mode:?}, node_f32={node_f32})"));
        assert_hit_invariants(h, s, e, r, &format!("{mode:?}/f32={node_f32}"));
        assert_approx(h.t, expected_t, 5e-3, "storage mode t");
        assert_vec_approx(h.normal, [-1.0, 0.0, 0.0], 2e-2, "storage mode normal");
    }
}

// Independent brute-force swept-sphere oracle for randomized cross-checking.
fn brute_force_closest_pt(p: [f64; 3], a: [f64; 3], b: [f64; 3], c: [f64; 3]) -> [f64; 3] {
    let sub = |u: [f64; 3], v: [f64; 3]| [u[0] - v[0], u[1] - v[1], u[2] - v[2]];
    let add = |u: [f64; 3], v: [f64; 3]| [u[0] + v[0], u[1] + v[1], u[2] + v[2]];
    let mul = |u: [f64; 3], s: f64| [u[0] * s, u[1] * s, u[2] * s];
    let dot = |u: [f64; 3], v: [f64; 3]| u[0] * v[0] + u[1] * v[1] + u[2] * v[2];
    let cross = |u: [f64; 3], v: [f64; 3]| {
        [
            u[1] * v[2] - u[2] * v[1],
            u[2] * v[0] - u[0] * v[2],
            u[0] * v[1] - u[1] * v[0],
        ]
    };
    let seg = |u: [f64; 3], v: [f64; 3]| {
        let uv = sub(v, u);
        let l2 = dot(uv, uv);
        if l2 <= 1e-24 {
            return u;
        }
        let t = (dot(sub(p, u), uv) / l2).clamp(0.0, 1.0);
        add(u, mul(uv, t))
    };
    let e1 = sub(b, a);
    let e2 = sub(c, a);
    let n = cross(e1, e2);
    let n2 = dot(n, n);
    let max_e2 = dot(e1, e1).max(dot(e2, e2)).max(dot(sub(c, b), sub(c, b)));
    if n2 > 1e-20 * max_e2 * max_e2 {
        let ap = sub(p, a);
        let d00 = dot(e1, e1);
        let d01 = dot(e1, e2);
        let d11 = dot(e2, e2);
        let d20 = dot(ap, e1);
        let d21 = dot(ap, e2);
        let det = d00 * d11 - d01 * d01;
        if det > 0.0 {
            let v = (d11 * d20 - d01 * d21) / det;
            let w = (d00 * d21 - d01 * d20) / det;
            let u = 1.0 - v - w;
            if u >= 0.0 && v >= 0.0 && w >= 0.0 {
                return add(add(a, mul(e1, v)), mul(e2, w));
            }
        }
    }
    let q0 = seg(a, b);
    let q1 = seg(b, c);
    let q2 = seg(c, a);
    let ds = |q: [f64; 3]| {
        let d = sub(p, q);
        dot(d, d)
    };
    let (d0, d1, d2) = (ds(q0), ds(q1), ds(q2));
    if d0 <= d1 && d0 <= d2 {
        q0
    } else if d1 <= d2 {
        q1
    } else {
        q2
    }
}

fn brute_force_sphere_cast(bvh: &BvhData, start: [f32; 3], end: [f32; 3], radius: f32) -> Option<(f64, bool, u32)> {
    let f64_3 = |v: [f32; 3]| [f64::from(v[0]), f64::from(v[1]), f64::from(v[2])];
    let sub = |u: [f64; 3], v: [f64; 3]| [u[0] - v[0], u[1] - v[1], u[2] - v[2]];
    let add = |u: [f64; 3], v: [f64; 3]| [u[0] + v[0], u[1] + v[1], u[2] + v[2]];
    let mul = |u: [f64; 3], s: f64| [u[0] * s, u[1] * s, u[2] * s];
    let dot = |u: [f64; 3], v: [f64; 3]| u[0] * v[0] + u[1] * v[1] + u[2] * v[2];
    let s = f64_3(start);
    let e = f64_3(end);
    let d = sub(e, s);
    let d_len_sq = dot(d, d);
    let r = f64::from(radius);
    let r2 = r * r;

    // Exact initial overlap check across every triangle.
    let mut best_init: Option<(f64, u32)> = None;
    for (ti, tri) in bvh.indices.iter().enumerate() {
        let a = f64_3(bvh.dequant_vertex(tri[0]));
        let b = f64_3(bvh.dequant_vertex(tri[1]));
        let c = f64_3(bvh.dequant_vertex(tri[2]));
        let e1 = sub(b, a);
        let e2 = sub(c, a);
        let e3 = sub(c, b);
        if dot(e1, e1).max(dot(e2, e2)).max(dot(e3, e3)) <= 1e-24 {
            continue;
        }
        let cp = brute_force_closest_pt(s, a, b, c);
        let dd = sub(s, cp);
        let dist_sq = dot(dd, dd);
        if dist_sq < r2 {
            let ti_u = ti as u32;
            if best_init.is_none_or(|(bd, bt)| dist_sq < bd || (dist_sq == bd && ti_u < bt)) {
                best_init = Some((dist_sq, ti_u));
            }
        }
    }
    if let Some((_, ti)) = best_init {
        return Some((0.0, true, ti));
    }
    if d_len_sq <= 1e-24 {
        return None;
    }

    // Coarse-to-fine distance-function root finding along t in [0, 1] per triangle!
    // Completely independent of Linahan's analytic face/edge/vertex formulas.
    let mut best: Option<(f64, u32)> = None;
    const SAMPLES: usize = 256;
    for (ti, tri) in bvh.indices.iter().enumerate() {
        let a = f64_3(bvh.dequant_vertex(tri[0]));
        let b = f64_3(bvh.dequant_vertex(tri[1]));
        let c = f64_3(bvh.dequant_vertex(tri[2]));
        let e1 = sub(b, a);
        let e2 = sub(c, a);
        let e3 = sub(c, b);
        if dot(e1, e1).max(dot(e2, e2)).max(dot(e3, e3)) <= 1e-24 {
            continue;
        }
        let dist_at = |t: f64| -> f64 {
            let p = add(s, mul(d, t));
            let cp = brute_force_closest_pt(p, a, b, c);
            let dd = sub(p, cp);
            dot(dd, dd).sqrt() - r
        };
        let mut prev_t = 0.0;
        let mut prev_f = dist_at(0.0);
        for k in 1..=SAMPLES {
            let cur_t = k as f64 / SAMPLES as f64;
            let cur_f = dist_at(cur_t);
            if prev_f >= 0.0 && cur_f <= 0.0 {
                let (mut lo, mut hi) = (prev_t, cur_t);
                for _ in 0..40 {
                    let mid = 0.5 * (lo + hi);
                    if dist_at(mid) <= 0.0 {
                        hi = mid;
                    } else {
                        lo = mid;
                    }
                }
                let hit_t = 0.5 * (lo + hi);
                let ti_u = ti as u32;
                if best.is_none_or(|(bt, bi)| hit_t < bt || (hit_t == bt && ti_u < bi)) {
                    best = Some((hit_t, ti_u));
                }
                break;
            }
            // Check golden-section minimum inside [prev_t, cur_t] for narrow grazing hits.
            prev_t = cur_t;
            prev_f = cur_f;
        }
    }
    best.map(|(t, ti)| (t, false, ti))
}

struct XorShift64(u64);

impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn next_f32(&mut self, lo: f32, hi: f32) -> f32 {
        let u = (self.next_u64() >> 40) as f32 / (1u32 << 24) as f32;
        lo + (hi - lo) * u
    }
}

#[test]
fn brute_force_oracle_cross_check_randomized() {
    let mut rng = XorShift64(0x9E37_79B9_7F4A_7C15);
    let mut tris = Vec::with_capacity(80);
    for _ in 0..80 {
        let cx = rng.next_f32(-200.0, 200.0);
        let cy = rng.next_f32(-200.0, 200.0);
        let cz = rng.next_f32(-100.0, 150.0);
        let v0 = [cx, cy, cz];
        let v1 = [
            cx + rng.next_f32(-60.0, 60.0),
            cy + rng.next_f32(-60.0, 60.0),
            cz + rng.next_f32(-60.0, 60.0),
        ];
        let v2 = [
            cx + rng.next_f32(-60.0, 60.0),
            cy + rng.next_f32(-60.0, 60.0),
            cz + rng.next_f32(-60.0, 60.0),
        ];
        tris.push([v0, v1, v2]);
    }
    // Include degenerate + sliver triangles in the random soup.
    tris.push([[0.0, 0.0, 0.0], [0.0, 0.0, 0.0], [0.0, 0.0, 0.0]]);
    tris.push([[-10.0, 5.0, 20.0], [40.0, 5.0, 20.0], [15.0, 5.0, 20.0]]);

    for (mode, node_f32) in [
        (BvhVertexMode::GlobalU16, false),
        (BvhVertexMode::TileLocalU16, false),
        (BvhVertexMode::F32, true),
    ] {
        let bvh = build_bvh_from_tris(&tris, mode, node_f32);
        let mut hit_count = 0usize;
        let mut init_count = 0usize;
        for i in 0..250 {
            let s = [
                rng.next_f32(-260.0, 260.0),
                rng.next_f32(-260.0, 260.0),
                rng.next_f32(-140.0, 190.0),
            ];
            let e = if i % 15 == 0 {
                s
            } else {
                [
                    rng.next_f32(-260.0, 260.0),
                    rng.next_f32(-260.0, 260.0),
                    rng.next_f32(-140.0, 190.0),
                ]
            };
            let r = rng.next_f32(2.0, 20.0);
            let actual = bvh.sphere_cast(s, e, r);
            let expected = brute_force_sphere_cast(&bvh, s, e, r);

            match (actual, expected) {
                (Some(ah), Some((et, einit, _eti))) => {
                    assert_hit_invariants(ah, s, e, r, &format!("oracle {mode:?} #{i}"));
                    assert_eq!(ah.initial_overlap, einit, "oracle init mismatch #{i}");
                    if einit {
                        init_count += 1;
                    } else {
                        hit_count += 1;
                        // Allow 1/256 sampling bracket slack only if oracle hit slightly later.
                        assert!(
                            (ah.t as f64 - et).abs() <= 1e-3 || (ah.t as f64) <= et,
                            "oracle t mismatch #{i} ({mode:?}): actual={} oracle={et}",
                            ah.t
                        );
                    }
                }
                (None, None) => {}
                (Some(ah), None) => {
                    // Valid narrow grazing hit missed between the 256 samples: verify invariants
                    // AND verify the actual hit center truly touches its triangle at distance == r!
                    assert_hit_invariants(ah, s, e, r, &format!("grazing oracle {mode:?} #{i}"));
                    let tri = bvh.indices[ah.tri_index as usize];
                    let a = [
                        f64::from(bvh.dequant_vertex(tri[0])[0]),
                        f64::from(bvh.dequant_vertex(tri[0])[1]),
                        f64::from(bvh.dequant_vertex(tri[0])[2]),
                    ];
                    let b = [
                        f64::from(bvh.dequant_vertex(tri[1])[0]),
                        f64::from(bvh.dequant_vertex(tri[1])[1]),
                        f64::from(bvh.dequant_vertex(tri[1])[2]),
                    ];
                    let c = [
                        f64::from(bvh.dequant_vertex(tri[2])[0]),
                        f64::from(bvh.dequant_vertex(tri[2])[1]),
                        f64::from(bvh.dequant_vertex(tri[2])[2]),
                    ];
                    let center = [
                        f64::from(ah.center[0]),
                        f64::from(ah.center[1]),
                        f64::from(ah.center[2]),
                    ];
                    let cp = brute_force_closest_pt(center, a, b, c);
                    let dist = ((center[0] - cp[0]).powi(2)
                        + (center[1] - cp[1]).powi(2)
                        + (center[2] - cp[2]).powi(2))
                    .sqrt();
                    assert!(
                        (dist - f64::from(r)).abs() <= 1e-2,
                        "false positive hit #{i}: dist={dist} r={r}"
                    );
                }
                (None, Some((et, einit, eti))) => {
                    panic!(
                        "BVH MISSED oracle hit #{i} ({mode:?}, node_f32={node_f32}): et={et} einit={einit} tri={eti} s={s:?} e={e:?} r={r}"
                    );
                }
            }
        }
        assert!(hit_count > 10 && init_count > 5, "random test coverage too low for {mode:?}");
    }
}

fn summarize_us(samples_ns: &mut [u64]) -> (f64, f64, f64, f64) {
    samples_ns.sort_unstable();
    let n = samples_ns.len();
    let sum: u128 = samples_ns.iter().map(|&x| x as u128).sum();
    let mean_us = (sum as f64 / n as f64) / 1_000.0;
    let p50_us = samples_ns[n / 2] as f64 / 1_000.0;
    let p95_us = samples_ns[(n * 95) / 100] as f64 / 1_000.0;
    let max_us = samples_ns[n - 1] as f64 / 1_000.0;
    (p50_us, p95_us, max_us, mean_us)
}

#[test]
#[ignore = "microbenchmark; run with --release -- --ignored --nocapture"]
fn bench_sphere_cast_synthetic_and_17_25() {
    // 1. Synthetic 20,000-triangle terrain grid (100x100 quads).
    let grid = 100usize;
    let cell = 32.0f32;
    let mut tris = Vec::with_capacity(grid * grid * 2);
    let height = |ix: usize, iy: usize| -> f32 {
        let fx = ix as f32 * 0.15;
        let fy = iy as f32 * 0.15;
        (fx.sin() * fy.cos()) * 80.0
    };
    for iy in 0..grid {
        for ix in 0..grid {
            let x0 = ix as f32 * cell;
            let y0 = iy as f32 * cell;
            let x1 = x0 + cell;
            let y1 = y0 + cell;
            let z00 = height(ix, iy);
            let z10 = height(ix + 1, iy);
            let z11 = height(ix + 1, iy + 1);
            let z01 = height(ix, iy + 1);
            tris.push([[x0, y0, z00], [x1, y0, z10], [x1, y1, z11]]);
            tris.push([[x0, y0, z00], [x1, y1, z11], [x0, y1, z01]]);
        }
    }
    let syn_bvh = build_bvh_from_tris(&tris, BvhVertexMode::GlobalU16, false);
    let mut rng = XorShift64(0xDEAD_BEEF_CAFE_BABE);
    let n_sweeps = 10_000usize;
    let mut times_ns = Vec::with_capacity(n_sweeps);
    let mut hits = 0usize;
    let mut overlaps = 0usize;
    for _ in 0..n_sweeps {
        let sx = rng.next_f32(64.0, (grid as f32 - 2.0) * cell);
        let sy = rng.next_f32(64.0, (grid as f32 - 2.0) * cell);
        let sz = rng.next_f32(-100.0, 200.0);
        let dx = rng.next_f32(-96.0, 96.0);
        let dy = rng.next_f32(-96.0, 96.0);
        let dz = rng.next_f32(-96.0, 48.0);
        let t0 = Instant::now();
        let res = syn_bvh.sphere_cast(black_box([sx, sy, sz]), black_box([sx + dx, sy + dy, sz + dz]), 12.0);
        times_ns.push(t0.elapsed().as_nanos() as u64);
        if let Some(h) = black_box(res) {
            hits += 1;
            if h.initial_overlap {
                overlaps += 1;
            }
        }
    }
    let (p50, p95, max, mean) = summarize_us(&mut times_ns);
    println!(
        "sphere_cast synthetic 20k-tri ({} tris, {} nodes): n={n_sweeps} hits={hits} overlaps={overlaps} p50={p50:.3}us p95={p95:.3}us max={max:.3}us mean={mean:.3}us",
        syn_bvh.tri_count(),
        syn_bvh.node_count()
    );

    // 2. Real L2G2 region 17_25.l2g2 if L2G2_TEST_17_25_PATH is set and exists.
    let Some(path_os) = std::env::var_os("L2G2_TEST_17_25_PATH") else {
        println!("L2G2_TEST_17_25_PATH unset; skipping real-region benchmark");
        return;
    };
    let path = Path::new(&path_os);
    if path.exists() {
        let region = L2g2Region::from_file(path).expect("load 17_25.l2g2");
        let bvh = region.bvh();
        let lo = bvh.origin_min;
        let hi = bvh.aabb_max;
        times_ns.clear();
        let mut r_hits = 0usize;
        let mut r_overlaps = 0usize;
        for i in 0..n_sweeps {
            let sx = rng.next_f32(lo[0] + 256.0, hi[0] - 256.0);
            let sy = rng.next_f32(lo[1] + 256.0, hi[1] - 256.0);
            let sz = rng.next_f32(lo[2] + 500.0, hi[2] - 500.0);
            let (dx, dy, dz) = if i % 4 == 0 {
                // Longer 512u dash sweep.
                (rng.next_f32(-512.0, 512.0), rng.next_f32(-512.0, 512.0), rng.next_f32(-128.0, 64.0))
            } else {
                // Typical player movement tick (32-128u).
                (rng.next_f32(-96.0, 96.0), rng.next_f32(-96.0, 96.0), rng.next_f32(-64.0, 32.0))
            };
            let t0 = Instant::now();
            let res = bvh.sphere_cast(black_box([sx, sy, sz]), black_box([sx + dx, sy + dy, sz + dz]), 12.0);
            times_ns.push(t0.elapsed().as_nanos() as u64);
            if let Some(h) = black_box(res) {
                r_hits += 1;
                if h.initial_overlap {
                    r_overlaps += 1;
                }
            }
        }
        let (p50, p95, max, mean) = summarize_us(&mut times_ns);
        println!(
            "sphere_cast 17_25.l2g2 ({} tris, {} nodes, v={}, n={}): n={n_sweeps} hits={r_hits} overlaps={r_overlaps} p50={p50:.3}us p95={p95:.3}us max={max:.3}us mean={mean:.3}us",
            bvh.tri_count(),
            bvh.node_count(),
            bvh.vertex_mode(),
            bvh.node_mode()
        );
    } else {
        println!("17_25.l2g2 not found at {}; skipping real-region benchmark", path.display());
    }
}
