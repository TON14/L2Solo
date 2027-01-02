#![forbid(unsafe_code)]

//! Integration checks for M2b `l2-server` dual-mode geodata wiring, town-restart
//! fallback coordinates on denied death dismounts, and env-gated `.l2g2` samples.

use std::path::PathBuf;
use std::sync::Arc;

use l2_geodata_core::{
    AbShadowStats, DismountOutcome, GeodataFormat, GeodataWorld, L2G2_DISMOUNT_SEARCH_RADIUS,
    L2G2_MIN_WALK_CLEARANCE, L2g2Backend, L2g2Region, SERVER_Z_OFFSET, SHADOW_SAMPLE_CAP,
    ShadowMismatchSample, ShadowOp, SurfaceTag,
};

#[test]
fn server_default_geodata_format_is_l2j_and_parses_all_modes() {
    assert_eq!(GeodataFormat::default(), GeodataFormat::L2j);
    assert_eq!(GeodataFormat::parse("l2j"), Some(GeodataFormat::L2j));
    assert_eq!(GeodataFormat::parse("l2g2"), Some(GeodataFormat::L2g2));
    assert_eq!(GeodataFormat::parse("ab-shadow"), Some(GeodataFormat::AbShadow));
    assert_eq!(GeodataFormat::parse("invalid"), None);
}

#[test]
fn town_respawn_fallback_maps_roof_coords_to_expected_towns() {
    // Dion Smith roof (`20_22`) falls back to Dion town respawn coordinates.
    let dion = l2_world_data::restart::closest_town(18_834, 143_118, Some(-2528));
    assert_eq!(dion.key, "dion_town");
    let dion_dest = l2_world_data::restart::respawn_coords(18_834, 143_118, Some(-2528));
    assert_eq!(dion_dest.loc_z, -2704);

    // Talking Island Magic Shop SW roof (`17_25`) falls back to Talking Island respawn coordinates.
    let ti = l2_world_data::restart::closest_town(-84_984, 240_328, Some(-3325));
    assert_eq!(ti.key, "ti_village");
    let ti_dest = l2_world_data::restart::respawn_coords(-84_984, 240_328, Some(-3325));
    assert_eq!(ti_dest.loc_z, -3728);
}

#[test]
fn shadow_stats_cap_prevents_unbounded_growth() {
    let mut stats = AbShadowStats::default();
    for i in 0..(SHADOW_SAMPLE_CAP * 2) {
        stats.record_check();
        stats.record_mismatch(ShadowMismatchSample {
            op: ShadowOp::FloorZ,
            from: (i as i32, i as i32, 0),
            to: None,
            l2j: "Some(0)".to_string(),
            l2g2: "Some(26)".to_string(),
        });
    }
    assert_eq!(stats.samples.len(), SHADOW_SAMPLE_CAP);
    assert_eq!(stats.floor_z_mismatches, (SHADOW_SAMPLE_CAP * 2) as u64);
}

#[test]
fn env_gated_real_samples_dismount_and_ceiling_2025() {
    let Ok(raw) = std::env::var("L2G2_SAMPLE_DIR") else {
        eprintln!("skipping env_gated_real_samples_dismount_and_ceiling_2025: L2G2_SAMPLE_DIR not set");
        return;
    };
    let dir = PathBuf::from(raw);
    if !dir.is_dir() {
        eprintln!("skipping env_gated_real_samples_dismount_and_ceiling_2025: sample dir missing");
        return;
    }

    let r17 = Arc::new(L2g2Region::from_file(dir.join("17_25.l2g2")).expect("load 17_25.l2g2"));
    let r20 = Arc::new(L2g2Region::from_file(dir.join("20_22.l2g2")).expect("load 20_22.l2g2"));
    let mut backend = L2g2Backend::new();
    backend.register_shared_region(17, 25, r17);
    backend.register_shared_region(20, 22, r20);
    let world = GeodataWorld::new();
    let sz = |raw_z: f32| (raw_z + SERVER_Z_OFFSET).round() as i32;

    assert_eq!(backend.has_ceiling_within(19_314, 143_022, sz(-3042.0), 300), Some(true));
    assert_eq!(backend.has_ceiling_within(-84_760, 240_808, sz(-3754.0), 300), Some(false));
    match backend.safe_dismount_landing(
        18_834,
        143_118,
        sz(-2554.5),
        L2G2_MIN_WALK_CLEARANCE,
        L2G2_DISMOUNT_SEARCH_RADIUS,
        &world,
    ) {
        DismountOutcome::Relocate { z, tag, .. } => {
            assert_eq!(tag, SurfaceTag::Walkable);
            assert!(z < -2950.0, "expected street-connected ground, got server_z={z}");
        }
        other => panic!("expected Dion Smith Relocate, got {other:?}"),
    }
}
