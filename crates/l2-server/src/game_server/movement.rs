//! Movement handlers (move, stop, validate position).

use super::*;
use l2_c4_protocol::game_responses::{
    encode_console_text, encode_skill_duration_bar, ConsoleParam,
};

const CONSOLE_FALL_DAMAGE: i32 = 296;
const CONSOLE_DROWN_DAMAGE: i32 = 297;
const BREATH_GAUGE_COLOR: i32 = 2;
/// Maximum upward snap distance when correcting unshifted `RawUe2` (`-26u`)
/// client Z reports onto walkable `.l2g2` dry-land `floor_z` (`-26u` plus up
/// to `10u` slope/quantization margin, e.g. `32.08..32.89u` on shoreline
/// slopes, while staying below `46u` standing clearance and
/// `FALL_THROUGH_TOLERANCE = 100`).
const L2G2_RAW_Z_SNAP_MAX_UP: i64 = 36;
/// Maximum vertical offset between `reply_z` and walkable `floor_z` treated as
/// grounded (reuses `L2G2_RAW_Z_SNAP_MAX_UP = 36u` so raw `-26u` reports and
/// shoreline slope quantization stay grounded and never accumulate fall distance).
const GROUNDED_FLOOR_TOLERANCE_U: i64 = L2G2_RAW_Z_SNAP_MAX_UP;

#[inline]
fn surface_to_i32(sh: f64) -> i32 {
    if !sh.is_finite() {
        return 0;
    }
    sh.floor().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

/// Queries water surface height at `(x, y, z)` in server coordinates across
/// `.l2g2` `RWV1` volumes and server-frame `water_zones` (shifted `+26u` from
/// `c4_water_zones.json` once in `data_loader::load_water_zones`), returning
/// the true surface (never expanded by `surface_band`).
#[inline]
pub(super) fn query_water_surface_height(
    geo: &super::geodata::NativeGeodata,
    water_zones: &[l2_world_data::zones::WaterZone],
    x: i32,
    y: i32,
    z: i32,
    surface_band: i32,
) -> Option<f64> {
    let band = surface_band.max(0);
    if geo.has_l2g2_water_volumes(x, y) {
        return geo.l2g2_water_surface_height_with_band(x, y, z, band as f32);
    }
    l2_world_data::zones::water_zone_surface_with_band(water_zones, x, y, z, band)
        .map(f64::from)
}

/// Returns `true` when loaded geodata places a solid floor strictly above
/// `surface_server` (within [`l2_geodata_core::DRY_GROUND_ABOVE_WATER_MAX_Z`]), keeping dry
/// shorelines, piers, and raw `-26u` client Z reports above sea level out of
/// water without disqualifying swimmers under high multi-layer `.l2j` bridges.
#[inline]
fn is_dry_ground_above_water(
    geo: &mut super::geodata::NativeGeodata,
    x: i32,
    y: i32,
    z: i32,
    surface_server: f64,
) -> bool {
    if !geo.has_region_for(x, y) {
        return false;
    }
    geo.floor_z(x, y, z).is_some_and(|fz| {
        let fz_f = f64::from(fz);
        fz_f > surface_server && fz_f - surface_server <= l2_geodata_core::DRY_GROUND_ABOVE_WATER_MAX_Z
    })
}

/// Snaps an accepted dry-land client `loc_z` on an `.l2g2` region up to walkable
/// `floor_z` when the client reported unshifted `RawUe2` Z (`1..=36u` below
/// `floor_z`), leaving pure/fallback `.l2j` regions, `FALL_THROUGH_TOLERANCE`,
/// falling trajectories, and upper roofs (`> 100u` above `cur_z`) untouched.
#[inline]
fn snap_l2g2_dry_land_raw_z(
    geo: &mut super::geodata::NativeGeodata,
    cur_z: i32,
    loc_x: i32,
    loc_y: i32,
    loc_z: i32,
    floor_z: i32,
) -> Option<i32> {
    if !geo.uses_l2g2_format() || geo.loaded_l2j_floor_z(loc_x, loc_y, loc_z).is_some() {
        return None;
    }
    let dz = i64::from(floor_z) - i64::from(loc_z);
    if !(1..=L2G2_RAW_Z_SNAP_MAX_UP).contains(&dz) {
        return None;
    }
    if i64::from(floor_z) - i64::from(cur_z)
        > i64::from(l2_world_data::movement::FALL_THROUGH_TOLERANCE)
    {
        return None;
    }
    if !geo.is_walkable_stand_point_with_z_diff(loc_x, loc_y, floor_z, 1) {
        return None;
    }
    Some(floor_z)
}

/// Strict (`0`-band) submersion check shared by `sync_water_state`,
/// `on_stop_move`, `on_validate_position`, `enter_world`, and `teleport`.
///
/// Ensures the region covering `(x, y)` is loaded, prefers `RWV1` exclusively
/// when `has_l2g2_water_volumes(x, y)` is true, guards matched surfaces against
/// dry ground strictly above `surface_server`, and falls back to stamped static
/// water on non-`RWV1` regions only when no surface height matched.
#[inline]
pub(super) fn is_point_in_water(
    geo: &mut super::geodata::NativeGeodata,
    water_zones: &[l2_world_data::zones::WaterZone],
    x: i32,
    y: i32,
    z: i32,
) -> bool {
    geo.ensure_water_region_for(x, y);
    if geo.has_l2g2_water_volumes(x, y) {
        let Some(sh) = geo.l2g2_water_surface_height_with_band(x, y, z, 0.0) else {
            return false;
        };
        return !is_dry_ground_above_water(geo, x, y, z, sh);
    }
    if let Some(sh) = query_water_surface_height(geo, water_zones, x, y, z, 0) {
        return !is_dry_ground_above_water(geo, x, y, z, sh);
    }
    geo.is_in_static_water(x, y, z)
}

/// Samples the authoritative server-frame [`l2_geodata_core::WaterColumn`] at
/// `(x, y, z)` across `.l2g2` `RWV1` volumes (exclusive when present),
/// server-frame `water_zones`, and stamped static water, while excluding dry
/// shorelines/piers strictly above `surface_server` (within
/// [`l2_geodata_core::DRY_GROUND_ABOVE_WATER_MAX_Z`]).
fn water_column_at(
    geo: &mut super::geodata::NativeGeodata,
    water_zones: &[l2_world_data::zones::WaterZone],
    x: i32,
    y: i32,
    z: i32,
) -> Option<l2_geodata_core::WaterColumn> {
    geo.ensure_water_region_for(x, y);
    if geo.has_l2g2_water_volumes(x, y) {
        match geo.water_column(x, y, z) {
            Some(col) if !is_dry_ground_above_water(geo, x, y, z, f64::from(col.surface_server)) => {
                Some(col)
            }
            _ => None,
        }
    } else if let Some(sh) = query_water_surface_height(geo, water_zones, x, y, z, 0) {
        if is_dry_ground_above_water(geo, x, y, z, sh) {
            None
        } else {
            let sh_i = surface_to_i32(sh);
            let bed_z_server = if geo.has_region_for(x, y) {
                geo.floor_z(x, y, z)
                    .filter(|&fz| f64::from(fz) <= sh)
                    .map(|fz| fz as f32)
            } else {
                None
            };
            let bottom_server = water_zones
                .iter()
                .filter(|zone| zone.max_z == sh_i)
                .filter(|zone| l2_world_data::zones::water_zone_contains_with_band(zone, x, y, z, 0))
                .map(|zone| zone.min_z as f32)
                .reduce(f32::min)
                .unwrap_or_else(|| bed_z_server.unwrap_or(z as f32));
            Some(l2_geodata_core::WaterColumn {
                bottom_server,
                surface_server: sh as f32,
                bed_z_server,
                water_kind: l2_geodata_core::WaterKind::Unknown,
            })
        }
    } else if geo.is_in_static_water(x, y, z) {
        geo.static_water_bounds_at(x, y).map(|(min_z, max_z)| {
            let bed_z_server = if geo.has_region_for(x, y) {
                geo.floor_z(x, y, z)
                    .filter(|&fz| fz <= i32::from(max_z))
                    .map(|fz| fz as f32)
            } else {
                None
            };
            l2_geodata_core::WaterColumn {
                bottom_server: f32::from(min_z),
                surface_server: f32::from(max_z),
                bed_z_server,
                water_kind: l2_geodata_core::WaterKind::Unknown,
            }
        })
    } else {
        None
    }
}

/// Classifies an actor's [`l2_geodata_core::LiquidStatus`] at `(x, y, z)` using
/// hysteresis from `prev` and `eye_height` (`head_height_for_size(actor.size)`).
pub(super) fn liquid_status_at(
    geo: &mut super::geodata::NativeGeodata,
    water_zones: &[l2_world_data::zones::WaterZone],
    prev: l2_geodata_core::LiquidStatus,
    x: i32,
    y: i32,
    z: i32,
    eye_height: f32,
) -> l2_geodata_core::LiquidStatus {
    let column = water_column_at(geo, water_zones, x, y, z);
    l2_geodata_core::classify_liquid_status(prev, z as f32, eye_height, column)
}

/// Resolves the water surface for movement planning, applying the upward
/// `WATER_SURFACE_BAND_Z` tolerance while keeping flying wyverns and solid
/// docks/shorelines strictly above the true surface dry even when client click
/// Z is unshifted (`RawUe2`, `-26u` below `server_z`).
#[allow(clippy::too_many_arguments)]
#[inline]
fn resolve_move_water_surface(
    geo: &super::geodata::NativeGeodata,
    water_zones: &[l2_world_data::zones::WaterZone],
    x: i32,
    y: i32,
    z: i32,
    is_flying: bool,
    allow_band: bool,
    floor_z: Option<i32>,
) -> Option<f64> {
    if is_flying {
        return None;
    }
    let on_dry_ground_above = |sh: f64| {
        floor_z.is_some_and(|fz| {
            let fz_f = f64::from(fz);
            fz_f > sh && fz_f - sh <= l2_geodata_core::DRY_GROUND_ABOVE_WATER_MAX_Z
        })
    };
    if let Some(sh) = query_water_surface_height(geo, water_zones, x, y, z, 0) {
        return (!on_dry_ground_above(sh)).then_some(sh);
    }
    if !allow_band {
        return None;
    }
    let band = l2_world_data::zones::WATER_SURFACE_BAND_Z;
    let sh = query_water_surface_height(geo, water_zones, x, y, z, band)?;
    if on_dry_ground_above(sh) {
        return None;
    }
    Some(sh)
}

fn broadcast_water_char_info(
    state: &mut WorldState,
    conn_id: u64,
    outbound: &mut Vec<OutboundCmd>,
) {
    if let Some((_, ci_pkt)) = super::aoi::live_char_info_for_session(state, conn_id) {
        let viewers: Vec<u64> = state
            .sessions
            .get(&conn_id)
            .map(|s| {
                s.known_actors
                    .iter()
                    .filter_map(|id| state.char_to_conn.get(id).copied())
                    .collect()
            })
            .unwrap_or_default();
        for viewer_conn in viewers {
            queue_send(&mut state.sessions, viewer_conn, &ci_pkt, outbound);
        }
    }
}

/// Synchronizes a player's C4 [`l2_geodata_core::LiquidStatus`], `in_water`
/// swimming flag (`status.is_swimming()`), and `SetupGauge` breath bar (`0x6d`,
/// color `2`). Only eye-submerged actors (`status.is_submerged()`) start breath
/// timers and receive drowning damage; `Wading` stays dry-footed (walk/run speed,
/// no swim animation, no breath bar) and `SurfaceSwim` keeps swim speed without
/// consuming breath.
#[allow(clippy::too_many_arguments)]
pub(super) fn sync_water_state(
    world_data: &LoadedWorldData,
    state: &mut WorldState,
    conn_id: u64,
    x: i32,
    y: i32,
    z: i32,
    now_ms: u64,
    outbound: &mut Vec<OutboundCmd>,
) {
    let Some((
        char_id,
        prev_status,
        was_swimming,
        had_timers,
        is_flying,
        eye_height,
        breath_mul,
        breath_add,
    )) = state
        .sessions
        .get(&conn_id)
        .filter(|s| s.phase == ConnPhase::InWorld && s.pending_appear.is_none())
        .and_then(|s| {
            let actor = s.actor.as_ref()?;
            Some((
                actor.char_id,
                s.liquid_status,
                s.in_water,
                s.drown_at_ms.is_some() || s.next_drown_tick_ms.is_some(),
                is_flying_mount(s),
                l2_geodata_core::head_height_for_size(actor.size),
                actor.combat.breath_mul,
                actor.combat.breath_add,
            ))
        })
    else {
        return;
    };
    let Some(snap) = state.hot_world.get_entity(char_id as u32) else {
        return;
    };
    let was_submerged = prev_status.is_submerged();
    if (snap.flags & FLAG_ALIVE) == 0 {
        if was_swimming || was_submerged || prev_status.is_wet() || had_timers {
            if let Some(session) = state.sessions.get_mut(&conn_id) {
                session.liquid_status = l2_geodata_core::LiquidStatus::Dry;
                session.in_water = false;
                session.drown_at_ms = None;
                session.next_drown_tick_ms = None;
            }
            if was_submerged || had_timers {
                let pkt = encode_skill_duration_bar(0, BREATH_GAUGE_COLOR, 0);
                queue_send(&mut state.sessions, conn_id, &pkt, outbound);
            }
        }
        return;
    }

    let status = if is_flying {
        l2_geodata_core::LiquidStatus::Dry
    } else {
        liquid_status_at(
            &mut state.geodata,
            &world_data.water_zones,
            prev_status,
            x,
            y,
            z,
            eye_height,
        )
    };
    let swimming = status.is_swimming();
    let submerged = status.is_submerged();
    if let Some(session) = state.sessions.get_mut(&conn_id) {
        session.liquid_status = status;
        session.in_water = swimming;
        if swimming {
            session.fall_start_z = None;
        }
    }
    if submerged && !was_submerged {
        let params = l2_world_data::zones::compute_drowning_params(
            f64::from(snap.max_hp),
            breath_mul,
            breath_add,
        );
        let duration_u64 = params.duration_ms.max(0) as u64;
        let duration_i32 = duration_u64.min(i32::MAX as u64) as i32;
        let deadline = now_ms.saturating_add(duration_u64);
        if let Some(session) = state.sessions.get_mut(&conn_id) {
            session.drown_at_ms = Some(deadline);
            session.next_drown_tick_ms = Some(deadline);
        }
        let pkt = encode_skill_duration_bar(duration_i32, BREATH_GAUGE_COLOR, duration_i32);
        queue_send(&mut state.sessions, conn_id, &pkt, outbound);
    } else if !submerged && (was_submerged || had_timers) {
        if let Some(session) = state.sessions.get_mut(&conn_id) {
            session.drown_at_ms = None;
            session.next_drown_tick_ms = None;
        }
        let pkt = encode_skill_duration_bar(0, BREATH_GAUGE_COLOR, 0);
        queue_send(&mut state.sessions, conn_id, &pkt, outbound);
    }
    if swimming != was_swimming {
        broadcast_water_char_info(state, conn_id, outbound);
    }
}

/// Clears liquid state, underwater drowning timers, and dismisses the C4 breath gauge (`0x6d`).
pub(super) fn clear_water_state(
    state: &mut WorldState,
    conn_id: u64,
    outbound: &mut Vec<OutboundCmd>,
) {
    let (was_in_water, was_submerged, was_wet, had_timers) = state
        .sessions
        .get(&conn_id)
        .map(|s| {
            (
                s.in_water,
                s.liquid_status.is_submerged(),
                s.liquid_status.is_wet(),
                s.drown_at_ms.is_some() || s.next_drown_tick_ms.is_some(),
            )
        })
        .unwrap_or((false, false, false, false));
    if !was_in_water && !was_submerged && !was_wet && !had_timers {
        return;
    }
    if let Some(session) = state.sessions.get_mut(&conn_id) {
        session.liquid_status = l2_geodata_core::LiquidStatus::Dry;
        session.in_water = false;
        session.drown_at_ms = None;
        session.next_drown_tick_ms = None;
    }
    if was_submerged || was_in_water || had_timers {
        let pkt = encode_skill_duration_bar(0, BREATH_GAUGE_COLOR, 0);
        queue_send(&mut state.sessions, conn_id, &pkt, outbound);
    }
}

/// Applies due 1 Hz drowning damage ticks to submerged `InWorld` players whose
/// breath gauge has expired. Drowning bypasses CP, emits `StatusUpdate` and
/// `ConsoleText` 297, and triggers player death if HP reaches 0.
pub(super) fn tick_drowning(
    world_data: &LoadedWorldData,
    store: &Arc<Mutex<WorldStore>>,
    state: &mut WorldState,
    now_ms: u64,
    outbound: &mut Vec<OutboundCmd>,
) {
    struct MovingWaterSync {
        conn_id: u64,
        entity_id: u32,
        ix: i32,
        iy: i32,
        iz: i32,
        was_in_water: bool,
        swim_speed: i32,
        run_speed: i32,
        walk_speed: i32,
        walking: bool,
        dest_x: f32,
        dest_y: f32,
        dest_z: f32,
    }

    // Sync water state mid-leg for moving, alive, non-flying, non-boat players
    // so breath gauge, viewer `CharInfo` swimming bit, and speed flip before arrival.
    let moving_players: Vec<MovingWaterSync> = state
        .sessions
        .iter()
        .filter_map(|(&conn_id, s)| {
            if s.phase != ConnPhase::InWorld
                || s.pending_appear.is_some()
                || is_flying_mount(s)
            {
                return None;
            }
            let actor = s.actor.as_ref()?;
            if state.sim.vehicles.boat_id_for_char(actor.char_id) != 0 {
                return None;
            }
            let entity_id = actor.char_id as u32;
            let snap = state.hot_world.get_entity(entity_id)?;
            if (snap.flags & FLAG_ALIVE) == 0 || (snap.flags & FLAG_MOVING) == 0 {
                return None;
            }
            Some(MovingWaterSync {
                conn_id,
                entity_id,
                ix: f64_to_i32(f64::from(snap.x)),
                iy: f64_to_i32(f64::from(snap.y)),
                iz: f64_to_i32(f64::from(snap.z)),
                was_in_water: s.in_water,
                swim_speed: actor.swim_speed,
                run_speed: actor.run_speed,
                walk_speed: actor.walk_speed,
                walking: s.walking,
                dest_x: snap.dest_x,
                dest_y: snap.dest_y,
                dest_z: snap.dest_z,
            })
        })
        .collect();
    for m in moving_players {
        sync_water_state(world_data, state, m.conn_id, m.ix, m.iy, m.iz, now_ms, outbound);
        let now_in_water = state.sessions.get(&m.conn_id).is_some_and(|s| s.in_water);
        if now_in_water != m.was_in_water {
            let new_speed = if now_in_water && m.swim_speed > 0 {
                m.swim_speed
            } else if m.walking {
                m.walk_speed
            } else {
                m.run_speed
            };
            if new_speed > 0 {
                let _ = state.hot_world.set_destination(
                    m.entity_id,
                    m.dest_x,
                    m.dest_y,
                    m.dest_z,
                    new_speed as f32,
                );
            }
        }
    }

    let due: Vec<(u64, i64, f64, f64)> = state
        .sessions
        .iter()
        .filter_map(|(&conn_id, s)| {
            if s.phase != ConnPhase::InWorld
                || s.pending_appear.is_some()
                || !s.liquid_status.is_submerged()
            {
                return None;
            }
            if !s.next_drown_tick_ms.is_some_and(|t| t <= now_ms) {
                return None;
            }
            let actor = s.actor.as_ref()?;
            Some((
                conn_id,
                actor.char_id,
                actor.combat.breath_mul,
                actor.combat.breath_add,
            ))
        })
        .collect();

    for (conn_id, char_id, breath_mul, breath_add) in due {
        let entity_id = char_id as u32;
        let Some(snap) = state.hot_world.get_entity(entity_id) else {
            if let Some(session) = state.sessions.get_mut(&conn_id) {
                session.liquid_status = l2_geodata_core::LiquidStatus::Dry;
                session.in_water = false;
                session.drown_at_ms = None;
                session.next_drown_tick_ms = None;
            }
            continue;
        };
        if (snap.flags & FLAG_ALIVE) == 0 {
            if let Some(session) = state.sessions.get_mut(&conn_id) {
                session.liquid_status = l2_geodata_core::LiquidStatus::Dry;
                session.in_water = false;
                session.drown_at_ms = None;
                session.next_drown_tick_ms = None;
            }
            let pkt = encode_skill_duration_bar(0, BREATH_GAUGE_COLOR, 0);
            queue_send(&mut state.sessions, conn_id, &pkt, outbound);
            continue;
        }

        let params = l2_world_data::zones::compute_drowning_params(
            f64::from(snap.max_hp),
            breath_mul,
            breath_add,
        );
        let allow_hp = state
            .sessions
            .get(&conn_id)
            .is_none_or(|s| l2_hot_combat_core::can_change_hp(&super::effects::player_impairments(s, now_ms)));
        let new_hp = if allow_hp {
            (f64::from(snap.hp) - params.tick_damage_raw).max(0.0) as f32
        } else {
            snap.hp
        };
        if allow_hp {
            let _ = state.hot_world.set_vitals(
                entity_id,
                new_hp,
                snap.max_hp,
                snap.mp,
                snap.max_mp,
                snap.cp,
                snap.max_cp,
            );
            let status_pkt = build_vitals_status_update(
                char_id as i32,
                f64::from(new_hp),
                f64::from(snap.max_hp),
                f64::from(snap.mp),
                f64::from(snap.max_mp),
                f64::from(snap.cp),
                f64::from(snap.max_cp),
            );
            queue_send(&mut state.sessions, conn_id, &status_pkt, outbound);

            let console_dmg = params.console_damage.clamp(1, i64::from(i32::MAX)) as i32;
            let msg_pkt = encode_console_text(
                CONSOLE_DROWN_DAMAGE,
                &[ConsoleParam::Int {
                    kind: 1,
                    value: console_dmg,
                }],
            );
            queue_send(&mut state.sessions, conn_id, &msg_pkt, outbound);
        }

        if new_hp <= 0.0 {
            apply_lethal_env_damage(
                world_data, store, state, conn_id, char_id, entity_id, snap.flags, now_ms, true,
                outbound,
            );
        } else {
            if let Some(session) = state.sessions.get_mut(&conn_id) {
                session.next_drown_tick_ms = Some(now_ms.saturating_add(params.tick_ms.max(1) as u64));
            }
            if (snap.hp - new_hp).abs() > f32::EPSILON {
                super::items::refresh_player_conditional_stats_after_hp_change(
                    world_data,
                    store,
                    state,
                    conn_id,
                    super::items::HpRefreshChange {
                        old_hp: f64::from(snap.hp),
                        new_hp: f64::from(new_hp),
                        send_status_update: false,
                    },
                    outbound,
                );
            }
        }
    }
}

/// Applies active C4 swamp speed multiplier and Mother Tree regen bonuses to
/// a player's computed `EffectStatModifiers` so stat refreshes never drop them.
#[inline]
pub(super) fn apply_env_zone_mods(
    mods: &mut l2_hot_combat_core::EffectStatModifiers,
    swamp_move_mul: f64,
    mother_tree_regen: Option<(f64, f64)>,
) {
    if swamp_move_mul.is_finite() && (0.05..1.0).contains(&swamp_move_mul) {
        mods.run_spd_mul *= swamp_move_mul;
    }
    if let Some((hp_add, mp_add)) = mother_tree_regen {
        if hp_add.is_finite() && hp_add > 0.0 {
            mods.reg_hp_add += hp_add;
        }
        if mp_add.is_finite() && mp_add > 0.0 {
            mods.reg_mp_add += mp_add;
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_lethal_env_damage(
    world_data: &LoadedWorldData,
    store: &Arc<Mutex<WorldStore>>,
    state: &mut WorldState,
    conn_id: u64,
    char_id: i64,
    entity_id: u32,
    snap_flags: u32,
    now_ms: u64,
    clear_breath_gauge: bool,
    outbound: &mut Vec<OutboundCmd>,
) {
    apply_lethal_non_combat_death(
        world_data,
        store,
        state,
        conn_id,
        char_id,
        entity_id,
        entity_id,
        snap_flags,
        now_ms,
        clear_breath_gauge,
        outbound,
    );
}

/// Completes a non-melee lethal player death (environmental zone, drowning, or
/// fatal DoT) with arena/olympiad hooks, killer attribution, and full session cleanup.
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_lethal_non_combat_death(
    world_data: &LoadedWorldData,
    store: &Arc<Mutex<WorldStore>>,
    state: &mut WorldState,
    conn_id: u64,
    char_id: i64,
    entity_id: u32,
    killer_id: u32,
    snap_flags: u32,
    now_ms: u64,
    clear_breath_gauge: bool,
    outbound: &mut Vec<OutboundCmd>,
) {
    let _ = state
        .hot_world
        .set_flags(entity_id, snap_flags & !(FLAG_ALIVE | FLAG_COMBAT));
    let _ = state.hot_world.stop_movement(entity_id);
    super::arena::on_player_death(state, entity_id, killer_id);
    super::olympiad::on_player_death(state, entity_id, killer_id);
    let _ = super::death::on_player_died(
        world_data, store, state, conn_id, entity_id, killer_id, now_ms, outbound,
    );
    let mut had_effects = false;
    let mut had_water = false;
    state.npc_world.saved_positions.remove(&entity_id);
    if let Some(session) = state.sessions.get_mut(&conn_id) {
        had_water = session.liquid_status.is_submerged() || session.in_water || clear_breath_gauge;
        session.liquid_status = l2_geodata_core::LiquidStatus::Dry;
        session.in_water = false;
        session.drown_at_ms = None;
        session.next_drown_tick_ms = None;
        session.pending_resurrect = None;
        session.elemental_seeds.clear();
        let had_env_mods = (session.env_swamp_move_mul - 1.0).abs() > 1e-6
            || session.env_mother_tree.is_some();
        session.env_swamp_move_mul = 1.0;
        session.env_mother_tree = None;
        session.env_damage_next_ms.clear();
        session.env_poison_next_ms.clear();
        session.env_instant_skill_next_ms.clear();
        session.player_approach = None;
        session.combat.reset();
        let had_admin_buff = session.admin_buff_active;
        if had_admin_buff {
            session.admin_buff_active = false;
            session.pending_death_effect_recompute = true;
        }
        let (changed, preserved) =
            super::effects::clear_effects_on_death(&mut session.effects, now_ms);
        if changed {
            session.next_effect_expiry_ms = if preserved {
                super::effects::next_expiry_ms(&session.effects)
            } else {
                None
            };
            session.pending_death_effect_recompute = true;
            had_effects = true;
        } else if had_admin_buff {
            had_effects = true;
        } else if had_env_mods {
            session.pending_death_effect_recompute = true;
        }
    }
    let remaining_effects: Vec<super::effects::ActiveEffect> = if had_effects {
        state
            .sessions
            .get(&conn_id)
            .map(|s| s.effects.clone())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    if had_water {
        let gauge_pkt = encode_skill_duration_bar(0, BREATH_GAUGE_COLOR, 0);
        queue_send(&mut state.sessions, conn_id, &gauge_pkt, outbound);
    }
    if had_effects {
        let abn = super::effects::build_abnormal_status_update_packet(&remaining_effects, now_ms);
        let sb = super::effects::build_short_buff_status_update_packet(&remaining_effects, now_ms);
        queue_send(&mut state.sessions, conn_id, &abn, outbound);
        queue_send(&mut state.sessions, conn_id, &sb, outbound);
        super::party::broadcast_party_spelled_for_char(state, char_id, now_ms, outbound);
    }
    super::skill_requirements::clear_charges(state, conn_id, outbound);
    let die_pkt = encode_die(entity_id as i32, false, false, false, false);
    broadcast_to_player_and_viewers(state, conn_id, &die_pkt, outbound);
    super::summon::unsummon_for_owner_with_store(state, char_id, Some(store), outbound);
}

/// Synchronizes a player's active C4 environmental zones (swamp, Mother Tree,
/// damage, poison/effect) after login, movement, stop, validate, or teleport.
#[allow(clippy::too_many_arguments)]
pub(super) fn sync_environmental_zones(
    world_data: &LoadedWorldData,
    store: &Arc<Mutex<WorldStore>>,
    state: &mut WorldState,
    conn_id: u64,
    x: i32,
    y: i32,
    z: i32,
    now_ms: u64,
    outbound: &mut Vec<OutboundCmd>,
) {
    if world_data.env_zones.total_len() == 0 && world_data.special_zones.instant_skill.is_empty() {
        return;
    }
    let Some((entity_id, race, prev_swamp, prev_mt)) = state
        .sessions
        .get(&conn_id)
        .filter(|s| s.phase == ConnPhase::InWorld && s.pending_appear.is_none())
        .and_then(|s| {
            let actor = s.actor.as_ref()?;
            Some((
                actor.char_id as u32,
                actor.race,
                s.env_swamp_move_mul,
                s.env_mother_tree,
            ))
        })
    else {
        return;
    };
    let alive = state
        .hot_world
        .get_entity(entity_id)
        .is_some_and(|snap| (snap.flags & FLAG_ALIVE) != 0);
    if !alive {
        if let Some(session) = state.sessions.get_mut(&conn_id) {
            session.env_swamp_move_mul = 1.0;
            session.env_mother_tree = None;
            session.env_damage_next_ms.clear();
            session.env_poison_next_ms.clear();
            session.env_instant_skill_next_ms.clear();
        }
        return;
    }

    let fx = f64::from(x);
    let fy = f64::from(y);
    let fz = f64::from(z);
    let new_swamp = world_data.env_zones.swamp_move_mul_at(fx, fy, fz);
    let new_mt = world_data
        .env_zones
        .mother_tree_at(fx, fy, fz, race)
        .map(|mt| (mt.id, mt.hp_regen_bonus, mt.mp_regen_bonus, mt.leave_msg_id, mt.enter_msg_id));
    let active_dmg: Vec<(u32, u64)> = world_data
        .env_zones
        .active_damage_zones_at(fx, fy, fz)
        .map(|d| (d.id, d.initial_delay_ms))
        .collect();
    let active_poison: Vec<(u32, u64)> = world_data
        .env_zones
        .active_poison_zones_at(fx, fy, fz)
        .map(|p| (p.id, p.initial_delay_ms))
        .collect();
    let active_instant: Vec<(u32, u64)> = world_data
        .special_zones
        .active_instant_skill_zones_at(fx, fy, fz)
        .map(|z| (z.id, z.initial_delay_ms))
        .collect();

    let mut need_refresh = false;
    let mut sys_msgs: Vec<i32> = Vec::new();
    if let Some(session) = state.sessions.get_mut(&conn_id) {
        if (prev_swamp - new_swamp).abs() > 1e-6 {
            session.env_swamp_move_mul = new_swamp;
            need_refresh = true;
        }
        let next_mt_state = new_mt.map(|(id, hp, mp, leave, _)| (id, hp, mp, leave));
        if prev_mt.map(|t| t.0) != next_mt_state.map(|t| t.0) {
            if let Some((_, _, _, leave_msg)) = prev_mt
                && leave_msg > 0
            {
                sys_msgs.push(leave_msg);
            }
            if let Some((_, _, _, _, enter_msg)) = new_mt
                && enter_msg > 0
            {
                sys_msgs.push(enter_msg);
            }
            session.env_mother_tree = next_mt_state;
            need_refresh = true;
        }
        session
            .env_damage_next_ms
            .retain(|zid, _| active_dmg.iter().any(|&(id, _)| id == *zid));
        for (zid, delay_ms) in active_dmg {
            session
                .env_damage_next_ms
                .entry(zid)
                .or_insert_with(|| now_ms.saturating_add(delay_ms));
        }
        session
            .env_poison_next_ms
            .retain(|zid, _| active_poison.iter().any(|&(id, _)| id == *zid));
        for (zid, delay_ms) in active_poison {
            session
                .env_poison_next_ms
                .entry(zid)
                .or_insert_with(|| now_ms.saturating_add(delay_ms));
        }
        session
            .env_instant_skill_next_ms
            .retain(|zid, _| active_instant.iter().any(|&(id, _)| id == *zid));
        for (zid, delay_ms) in active_instant {
            session
                .env_instant_skill_next_ms
                .entry(zid)
                .or_insert_with(|| now_ms.saturating_add(delay_ms));
        }
    }

    for msg_id in sys_msgs {
        let pkt = encode_console_text(msg_id, &[]);
        queue_send(&mut state.sessions, conn_id, &pkt, outbound);
    }
    if need_refresh {
        super::effects::refresh_player_after_effect_change(
            world_data, store, state, conn_id, now_ms, true, outbound,
        );
    }
}

/// Applies due C4 environmental damage-zone and poison/effect-zone ticks.
pub(super) fn tick_environmental_zones(
    world_data: &LoadedWorldData,
    store: &Arc<Mutex<WorldStore>>,
    state: &mut WorldState,
    now_ms: u64,
    outbound: &mut Vec<OutboundCmd>,
) {
    if world_data.env_zones.damage.is_empty()
        && world_data.env_zones.poison.is_empty()
        && world_data.special_zones.instant_skill.is_empty()
    {
        return;
    }
    let due_damage: Vec<(u64, i64, u32)> = state
        .sessions
        .iter()
        .flat_map(|(&conn_id, s)| {
            let char_id = s
                .actor
                .as_ref()
                .filter(|_| s.phase == ConnPhase::InWorld && s.pending_appear.is_none())
                .map(|a| a.char_id);
            s.env_damage_next_ms
                .iter()
                .filter_map(move |(&zid, &due)| {
                    (due <= now_ms).then_some(char_id.map(|cid| (conn_id, cid, zid)))?
                })
        })
        .collect();
    for (conn_id, char_id, zid) in due_damage {
        let Some(zone) = world_data.env_zones.damage.iter().find(|z| z.id == zid) else {
            if let Some(s) = state.sessions.get_mut(&conn_id) {
                s.env_damage_next_ms.remove(&zid);
            }
            continue;
        };
        let entity_id = char_id as u32;
        let Some(snap) = state.hot_world.get_entity(entity_id) else {
            continue;
        };
        if (snap.flags & FLAG_ALIVE) == 0
            || !zone.default_enabled
            || !zone
                .shape
                .contains(f64::from(snap.x), f64::from(snap.y), f64::from(snap.z))
        {
            if let Some(s) = state.sessions.get_mut(&conn_id) {
                s.env_damage_next_ms.remove(&zid);
            }
            continue;
        }
        let (allow_hp, allow_mp, area_mul, area_diff) = state
            .sessions
            .get(&conn_id)
            .map(|s| {
                let imp = super::effects::player_impairments(s, now_ms);
                let (mul, diff) = super::effects::player_area_damage_modifiers(s, now_ms);
                (
                    l2_hot_combat_core::can_change_hp(&imp),
                    l2_hot_combat_core::can_change_mp(&imp),
                    mul,
                    diff,
                )
            })
            .unwrap_or((true, true, 1.0, 0.0));
        let zone_hp_dmg = l2_hot_combat_core::apply_area_damage_mod(
            zone.dmg_hp_per_sec,
            area_mul,
            area_diff,
        );
        let new_hp = if allow_hp {
            (f64::from(snap.hp) - zone_hp_dmg).max(0.0) as f32
        } else {
            snap.hp
        };
        let new_mp = if allow_mp {
            (f64::from(snap.mp) - zone.dmg_mp_per_sec).max(0.0) as f32
        } else {
            snap.mp
        };
        if (new_hp - snap.hp).abs() > f32::EPSILON || (new_mp - snap.mp).abs() > f32::EPSILON {
            let _ = state.hot_world.set_vitals(
                entity_id,
                new_hp,
                snap.max_hp,
                new_mp,
                snap.max_mp,
                snap.cp,
                snap.max_cp,
            );
            let status_pkt = build_vitals_status_update(
                char_id as i32,
                f64::from(new_hp),
                f64::from(snap.max_hp),
                f64::from(new_mp),
                f64::from(snap.max_mp),
                f64::from(snap.cp),
                f64::from(snap.max_cp),
            );
            queue_send(&mut state.sessions, conn_id, &status_pkt, outbound);
        }
        if new_hp <= 0.0 {
            apply_lethal_env_damage(
                world_data, store, state, conn_id, char_id, entity_id, snap.flags, now_ms, false,
                outbound,
            );
        } else {
            if let Some(s) = state.sessions.get_mut(&conn_id) {
                s.env_damage_next_ms
                    .insert(zid, now_ms.saturating_add(zone.reuse_ms.max(100)));
            }
            if (snap.hp - new_hp).abs() > f32::EPSILON {
                super::items::refresh_player_conditional_stats_after_hp_change(
                    world_data,
                    store,
                    state,
                    conn_id,
                    super::items::HpRefreshChange {
                        old_hp: f64::from(snap.hp),
                        new_hp: f64::from(new_hp),
                        send_status_update: false,
                    },
                    outbound,
                );
            }
        }
    }

    let due_poison: Vec<(u64, i64, u32)> = state
        .sessions
        .iter()
        .flat_map(|(&conn_id, s)| {
            let char_id = s
                .actor
                .as_ref()
                .filter(|_| s.phase == ConnPhase::InWorld && s.pending_appear.is_none())
                .map(|a| a.char_id);
            s.env_poison_next_ms
                .iter()
                .filter_map(move |(&zid, &due)| {
                    (due <= now_ms).then_some(char_id.map(|cid| (conn_id, cid, zid)))?
                })
        })
        .collect();
    for (conn_id, char_id, zid) in due_poison {
        let Some(zone) = world_data.env_zones.poison.iter().find(|z| z.id == zid) else {
            if let Some(s) = state.sessions.get_mut(&conn_id) {
                s.env_poison_next_ms.remove(&zid);
            }
            continue;
        };
        let entity_id = char_id as u32;
        let Some(snap) = state.hot_world.get_entity(entity_id) else {
            continue;
        };
        if (snap.flags & FLAG_ALIVE) == 0
            || !zone.default_enabled
            || !zone
                .shape
                .contains(f64::from(snap.x), f64::from(snap.y), f64::from(snap.z))
        {
            if let Some(s) = state.sessions.get_mut(&conn_id) {
                s.env_poison_next_ms.remove(&zid);
            }
            continue;
        }
        let landed = zone.chance_pct >= 100
            || (zone.chance_pct > 0 && state.npc_world.rng.next_f64() * 100.0 < f64::from(zone.chance_pct));
        let mut applied = false;
        let next_seq = &mut state.npc_world.next_effect_seq;
        if let Some(s) = state.sessions.get_mut(&conn_id) {
            s.env_poison_next_ms
                .insert(zid, now_ms.saturating_add(zone.reuse_ms.max(100)));
            if landed {
                let primary_skill = l2_world_data::zones::PoisonZoneExtraSkill {
                    skill_id: zone.skill_id,
                    skill_level: zone.skill_level,
                    duration_ms: zone.duration_ms,
                    tick_ms: zone.tick_ms,
                    dmg_per_tick: zone.dmg_per_tick,
                    p_atk_spd_mul: zone.p_atk_spd_mul,
                    p_def_mul: None,
                    abnormal: zone.abnormal.clone(),
                };
                for skill in std::iter::once(&primary_skill).chain(zone.extra_skills.iter()) {
                    let mut stats = Vec::new();
                    if let Some(mul) = skill.p_atk_spd_mul {
                        stats.push(("pAtkSpdMul".to_string(), mul));
                    }
                    if let Some(mul) = skill.p_def_mul {
                        stats.push(("pDefMul".to_string(), mul));
                    }
                    let dot = (skill.tick_ms > 0 && skill.dmg_per_tick > 0.0).then(|| {
                        super::effects::PeriodicTick {
                            interval_ms: skill.tick_ms,
                            remaining: (skill.duration_ms / skill.tick_ms).max(1) as u32,
                            amount: skill.dmg_per_tick,
                            next_at_ms: now_ms.saturating_add(skill.tick_ms),
                        }
                    });
                    let (def_name, def_power, def_buff, def_spell, def_dist) = world_data
                        .skill_def(skill.skill_id)
                        .map(|d| {
                            let power = d
                                .resolve_level_def(skill.skill_level)
                                .map_or(0.0, |lv| lv.power);
                            (
                                d.name.as_str(),
                                power,
                                f64::from(d.buff),
                                d.spell,
                                f64::from(d.distance),
                            )
                        })
                        .unwrap_or((
                            zone_skill_fallback_name(skill.skill_id),
                            0.0,
                            skill.duration_ms as f64,
                            true,
                            0.0,
                        ));
                    let semantic = l2_skills_core::skill_rules::resolve_rule(
                        skill.skill_id as i32,
                        skill.skill_level,
                        def_name,
                        def_power,
                        def_buff,
                        def_spell,
                        def_dist,
                    );
                    // Area skills 4145/4146/4150/4698 have no explicit entry in
                    // skill_rules_data.rs, so infer() defaults them to "buff".
                    // Classify known hazard/stat-reduction zone skills as Debuff,
                    // otherwise derive EffectKind from semantic.effect_type.
                    let kind = if matches!(
                        skill.skill_id,
                        4070 | 4145 | 4146 | 4148 | 4150 | 4624 | 4698
                    ) || skill.dmg_per_tick > 0.0
                        || skill.p_atk_spd_mul.is_some_and(|m| m < 1.0)
                        || skill.p_def_mul.is_some_and(|m| m < 1.0)
                    {
                        l2_hot_combat_core::EffectKind::Debuff
                    } else {
                        match semantic.effect_type.as_deref() {
                            Some("buff") => l2_hot_combat_core::EffectKind::Buff,
                            Some("item_passive") => l2_hot_combat_core::EffectKind::ItemPassive,
                            _ => l2_hot_combat_core::EffectKind::Debuff,
                        }
                    };
                    let key = skill
                        .abnormal
                        .as_deref()
                        .or(semantic.effect.as_deref())
                        .unwrap_or(if kind == l2_hot_combat_core::EffectKind::Buff {
                            "area_buff"
                        } else {
                            "area_debuff"
                        })
                        .to_string();
                    let category = if semantic.effect.is_some() {
                        let raw = semantic
                            .effect_trait
                            .as_deref()
                            .unwrap_or(semantic.trait_name.as_str());
                        if !raw.is_empty() && raw != "none" {
                            raw.to_string()
                        } else {
                            key.clone()
                        }
                    } else {
                        key.clone()
                    };
                    let stack_family = semantic.stack_family.clone();
                    let stats_refs: Vec<(&str, f64)> =
                        stats.iter().map(|(k, v)| (k.as_str(), *v)).collect();
                    let stack_order = l2_hot_combat_core::effects::resolve_effect_stack_order(
                        semantic.stack_order,
                        stack_family.as_deref(),
                        &stats_refs,
                        skill.skill_level,
                    );
                    let incoming = super::effects::ActiveEffect {
                        key,
                        id: skill.skill_id,
                        level: skill.skill_level,
                        name: def_name.to_string(),
                        kind,
                        category,
                        stack_family,
                        stack_order,
                        dispellable: true,
                        toggle: false,
                        stats,
                        conditional_stats: Vec::new(),
                        bool_stats: Vec::new(),
                        dot,
                        hot: None,
                        mana_dot: None,
                        mana_hot: None,
                        source_id: 0,
                        source_playable: false,
                        expires_at_ms: Some(now_ms.saturating_add(skill.duration_ms)),
                        sequence: 0,
                    };
                    if super::effects::apply_to_store(&mut s.effects, next_seq, incoming, now_ms)
                        .is_some()
                    {
                        s.next_effect_expiry_ms = super::effects::next_expiry_ms(&s.effects);
                        applied = true;
                    }
                }
            }
        }
        if applied {
            super::effects::refresh_player_after_effect_change(
                world_data, store, state, conn_id, now_ms, true, outbound,
            );
        }
    }

    let due_instant: Vec<(u64, i64, u32)> = state
        .sessions
        .iter()
        .flat_map(|(&conn_id, s)| {
            let char_id = s
                .actor
                .as_ref()
                .filter(|_| s.phase == ConnPhase::InWorld && s.pending_appear.is_none())
                .map(|a| a.char_id);
            s.env_instant_skill_next_ms
                .iter()
                .filter_map(move |(&zid, &due)| {
                    (due <= now_ms).then_some(char_id.map(|cid| (conn_id, cid, zid)))?
                })
        })
        .collect();
    for (conn_id, char_id, zid) in due_instant {
        let Some(zone) = world_data
            .special_zones
            .instant_skill
            .iter()
            .find(|z| z.id == zid)
        else {
            if let Some(s) = state.sessions.get_mut(&conn_id) {
                s.env_instant_skill_next_ms.remove(&zid);
            }
            continue;
        };
        let entity_id = char_id as u32;
        let Some(snap) = state.hot_world.get_entity(entity_id) else {
            continue;
        };
        if (snap.flags & FLAG_ALIVE) == 0
            || !zone.default_enabled
            || !zone
                .shape
                .contains(f64::from(snap.x), f64::from(snap.y), f64::from(snap.z))
        {
            if let Some(s) = state.sessions.get_mut(&conn_id) {
                s.env_instant_skill_next_ms.remove(&zid);
            }
            continue;
        }
        let landed = zone.skill_prob >= 100
            || (zone.skill_prob > 0
                && state.npc_world.rng.next_f64() * 100.0 < f64::from(zone.skill_prob));
        let mut dispelled = false;
        if let Some(s) = state.sessions.get_mut(&conn_id) {
            s.env_instant_skill_next_ms
                .insert(zid, now_ms.saturating_add(zone.unit_tick_ms.max(100)));
            if landed && !zone.dispel_skill_ids.is_empty() {
                let before = s.effects.len();
                s.effects
                    .retain(|e| !zone.dispel_skill_ids.contains(&e.id));
                if s.effects.len() != before {
                    s.next_effect_expiry_ms = super::effects::next_expiry_ms(&s.effects);
                    dispelled = true;
                }
            }
        }
        if dispelled {
            super::effects::refresh_player_after_effect_change(
                world_data, store, state, conn_id, now_ms, true, outbound,
            );
        }
    }
}

fn zone_skill_fallback_name(skill_id: u32) -> &'static str {
    match skill_id {
        4070 => "Decrease Atk. Spd.",
        4145 => "Decrease P. Atk.",
        4146 => "Decrease P. Def.",
        4148 => "Poison",
        4150 => "Lava Burn",
        4559 => "Big Head",
        4624 => "Decrease HP Regen",
        _ => "Area Effect",
    }
}

#[inline]
fn is_flying_mount(session: &ConnSession) -> bool {
    session.mount_npc_id == l2_siege_core::rules::WYVERN_NPC_ID
}

/// Validates a client-requested airborne wyvern step `(cur -> dst)` against
/// `can_fly_at` and `slide_move_wyvern`, returning the accepted/clamped position
/// or `None` when denied/blocked with `< 16u` displacement.
fn validate_wyvern_step(
    geo: &mut super::geodata::NativeGeodata,
    cur: (i32, i32, i32),
    dst: (i32, i32, i32),
) -> Option<(i32, i32, i32)> {
    if !geo.can_fly_at(dst.0, dst.1, dst.2) {
        return None;
    }
    let Some(res) = geo.slide_move_wyvern(
        cur,
        dst,
        l2_geodata_core::WYVERN_CAPSULE_RADIUS_U,
    ) else {
        return Some(dst);
    };
    if res.denied_reason.is_some() {
        return None;
    }
    let ex = f64_to_i32(f64::from(res.end[0]).round());
    let ey = f64_to_i32(f64::from(res.end[1]).round());
    let ez = f64_to_i32(f64::from(res.end[2]).round());
    let moved_3d = (f64::from(ex - cur.0).powi(2)
        + f64::from(ey - cur.1).powi(2)
        + f64::from(ez - cur.2).powi(2))
    .sqrt();
    if res.blocked && moved_3d < 16.0 {
        return None;
    }
    Some((ex, ey, ez))
}

/// Surface-height margin passed to `walk_straight_floating_end` on shoreline
/// `wet_ok` traces so unrounded `f32` beach heights that `geo.floor_z` rounds
/// down to `<= sh` do not prematurely trip `trace_floating_region_server`'s
/// `floor_z > sh - 0.5` cutoff (`0.5` `round()` + `0.5` `sh - 0.5` + `0.05`
/// `f32` epsilon). Endpoints remain clamped to `<= sh_i`, so this never raises
/// swimming height, and walls/cliffs (`normal[2] <= 0.5`) remain strictly blocked.
const SHORE_FLOAT_SURFACE_EPS: f64 = 1.05;

/// Returns `true` when `(mx, my)` at a shoreline transition lies in water
/// rather than on dry ground strictly above `surface_server` (within
/// [`l2_geodata_core::DRY_GROUND_ABOVE_WATER_MAX_Z`]).
///
/// Uses a two-stage `floor_z` probe anchored to the water surface `sh_i`:
/// 1. First probes `sh_i` (up to `sh_i + 32`), preserving under-pier water as
///    wet when a seabed exists beneath an overhead pier deck.
/// 2. Falls back to `sh_i + 96` (up to `sh_i + 128`) only when Stage 1 returns
///    `None`, keeping high sloped beaches and dunes above `sh_i + 32` dry
///    without latching onto overhead pier decks.
#[inline]
fn is_shore_sample_wet(
    geo: &mut super::geodata::NativeGeodata,
    water_zones: &[l2_world_data::zones::WaterZone],
    mx: i32,
    my: i32,
    z_hint: i32,
    check_floor: bool,
) -> bool {
    let Some(sh) = query_water_surface_height(geo, water_zones, mx, my, z_hint, 0) else {
        return false;
    };
    if !check_floor {
        return true;
    }
    let sh_i = surface_to_i32(sh);
    let floor = geo
        .floor_z(mx, my, sh_i)
        .or_else(|| geo.floor_z(mx, my, sh_i.saturating_add(96)));
    floor.is_none_or(|fz| {
        let fz_f = f64::from(fz);
        fz_f <= sh || fz_f - sh > l2_geodata_core::DRY_GROUND_ABOVE_WATER_MAX_Z
    })
}

enum PartialWaterTrace {
    Reached((i32, i32, i32), bool),
    Clamped((i32, i32, i32), bool),
    Rejected,
}

/// Splits a `dry -> wet` or `wet -> dry` movement leg at the water boundary so
/// entering water swims to the surface (never tracing the seabed from `start_cell_z`)
/// and exiting onto shoreline respects walkable terrain, walls, cliffs, and closed doors.
#[allow(clippy::too_many_arguments)]
fn trace_partial_water_move(
    geo: &mut super::geodata::NativeGeodata,
    water_zones: &[l2_world_data::zones::WaterZone],
    cur: (i32, i32, i32),
    start_cell_z: i32,
    dst: (i32, i32, i32),
    end_cell_z: i32,
    start_surface: Option<f64>,
    end_surface: Option<f64>,
    has_geo_from: bool,
    has_geo_to: bool,
) -> PartialWaterTrace {
    let lerp_xy = |t: f64| -> (i32, i32) {
        (
            f64_to_i32(f64::from(cur.0) + f64::from(dst.0 - cur.0) * t),
            f64_to_i32(f64::from(cur.1) + f64::from(dst.1 - cur.1) * t),
        )
    };
    let horiz = (f64::from(dst.0 - cur.0)).hypot(f64::from(dst.1 - cur.1));
    let check_floor = has_geo_from || has_geo_to;
    match (start_surface, end_surface) {
        (None, Some(end_sh)) => {
            let end_sh_i = surface_to_i32(end_sh);
            let wet_dst_z = dst.2.min(end_sh_i);
            let mut lo = 0.0_f64;
            let mut hi = 1.0_f64;
            for _ in 0..14 {
                let mid = (lo + hi) * 0.5;
                let (mx, my) = lerp_xy(mid);
                if is_shore_sample_wet(geo, water_zones, mx, my, wet_dst_z, check_floor) {
                    hi = mid;
                } else {
                    lo = mid;
                }
            }
            let (last_dry_x, last_dry_y) = lerp_xy(lo);
            let (first_wet_x, first_wet_y) = lerp_xy(hi);
            let edge_dist = (f64::from(first_wet_x - last_dry_x))
                .hypot(f64::from(first_wet_y - last_dry_y));
            // Guarantee a non-degenerate transition edge (>= 1..2u past last_dry) so
            // rounding collisions do not short-circuit the waterline ray check.
            let (edge_wet_x, edge_wet_y) = if edge_dist >= 1.5 {
                (first_wet_x, first_wet_y)
            } else {
                let rdx = f64::from(dst.0 - last_dry_x);
                let rdy = f64::from(dst.1 - last_dry_y);
                let rem = rdx.hypot(rdy);
                if rem <= 2.0 {
                    (dst.0, dst.1)
                } else {
                    let step = 2.0;
                    (
                        last_dry_x.saturating_add(f64_to_i32((rdx / rem * step).round())),
                        last_dry_y.saturating_add(f64_to_i32((rdy / rem * step).round())),
                    )
                }
            };
            let entry_sh = query_water_surface_height(
                geo,
                water_zones,
                edge_wet_x,
                edge_wet_y,
                wet_dst_z,
                0,
            )
            .unwrap_or(end_sh);
            let entry_sh_i = surface_to_i32(entry_sh);
            let dry_dist = horiz * lo;
            let wet_dist = horiz * (1.0 - hi);
            let last_dry_floor = if has_geo_from && dry_dist >= 1.0 {
                geo.floor_z(last_dry_x, last_dry_y, cur.2)
                    .unwrap_or(start_cell_z)
            } else {
                start_cell_z
            };
            let mut wet_start = (edge_wet_x, edge_wet_y, entry_sh_i);
            let mut coastal_drop_cleared = false;
            if has_geo_from && dry_dist >= 1.0 {
                let dry_res = geo.walk_straight_end_with_drops(
                    (cur.0, cur.1, start_cell_z),
                    (last_dry_x, last_dry_y, last_dry_floor),
                    true,
                    true,
                );
                if dry_res.drop_used.is_some_and(|d| d.kind.is_water()) {
                    let land_x = f64_to_i32(dry_res.end_pos[0].round());
                    let land_y = f64_to_i32(dry_res.end_pos[1].round());
                    let water_sh = query_water_surface_height(
                        geo,
                        water_zones,
                        land_x,
                        land_y,
                        wet_dst_z,
                        0,
                    )
                    .unwrap_or(entry_sh);
                    wet_start = (land_x, land_y, surface_to_i32(water_sh));
                    coastal_drop_cleared = true;
                } else if !dry_res.reached {
                    let dry_stop = (
                        f64_to_i32(dry_res.end_pos[0].round()),
                        f64_to_i32(dry_res.end_pos[1].round()),
                        f64_to_i32(dry_res.end_pos[2].round()),
                    );
                    if let Some((cx, cy)) = geo.check_coastal_no_poly_drop(
                        dry_stop,
                        (edge_wet_x, edge_wet_y),
                        (dst.0, dst.1),
                        entry_sh,
                    ) {
                        let water_sh = query_water_surface_height(
                            geo,
                            water_zones,
                            cx,
                            cy,
                            wet_dst_z,
                            0,
                        )
                        .unwrap_or(entry_sh);
                        wet_start = (cx, cy, surface_to_i32(water_sh));
                        coastal_drop_cleared = true;
                    } else {
                        let step_dist = (f64::from(dry_stop.0 - cur.0))
                            .hypot(f64::from(dry_stop.1 - cur.1));
                        if step_dist < 16.0 || geo.is_in_virtual_obstacle(dry_stop.0, dry_stop.1) {
                            return PartialWaterTrace::Rejected;
                        }
                        return PartialWaterTrace::Clamped(dry_stop, false);
                    }
                }
            }
            if !coastal_drop_cleared {
                // Always verify no railing, wall, cliff, or closed door sits right at the
                // waterline edge before entering the water volume.
                let edge_z = last_dry_floor.max(entry_sh_i).saturating_add(16);
                let (edge_ok, _) = geo.walk_straight_floating_end(
                    (last_dry_x, last_dry_y, edge_z),
                    (edge_wet_x, edge_wet_y, edge_z),
                    None,
                );
                if !edge_ok {
                    if has_geo_from
                        && let Some((cx, cy)) = geo.check_coastal_no_poly_drop(
                            (last_dry_x, last_dry_y, last_dry_floor),
                            (edge_wet_x, edge_wet_y),
                            (dst.0, dst.1),
                            entry_sh,
                        )
                    {
                        let water_sh = query_water_surface_height(
                            geo,
                            water_zones,
                            cx,
                            cy,
                            wet_dst_z,
                            0,
                        )
                        .unwrap_or(entry_sh);
                        wet_start = (cx, cy, surface_to_i32(water_sh));
                    } else {
                        let step_dist = (f64::from(last_dry_x - cur.0))
                            .hypot(f64::from(last_dry_y - cur.1));
                        if step_dist < 16.0 || geo.is_in_virtual_obstacle(last_dry_x, last_dry_y) {
                            return PartialWaterTrace::Rejected;
                        }
                        return PartialWaterTrace::Clamped(
                            (last_dry_x, last_dry_y, last_dry_floor),
                            false,
                        );
                    }
                }
            }
            let (wet_ok, wet_stop) = geo.walk_straight_floating_end(
                wet_start,
                (dst.0, dst.1, wet_dst_z),
                Some(end_sh.max(entry_sh) + SHORE_FLOAT_SURFACE_EPS),
            );
            let use_swim_speed = dry_dist < 16.0 || wet_dist > dry_dist;
            if !wet_ok {
                let wet_step = (f64::from(wet_stop.0 - wet_start.0))
                    .hypot(f64::from(wet_stop.1 - wet_start.1));
                if wet_step < 16.0 && dry_dist >= 16.0 && !geo.is_in_virtual_obstacle(last_dry_x, last_dry_y) {
                    return PartialWaterTrace::Clamped(
                        (last_dry_x, last_dry_y, last_dry_floor),
                        false,
                    );
                }
                let step_dist =
                    (f64::from(wet_stop.0 - cur.0)).hypot(f64::from(wet_stop.1 - cur.1));
                if step_dist < 16.0 || geo.is_in_virtual_obstacle(wet_stop.0, wet_stop.1) {
                    return PartialWaterTrace::Rejected;
                }
                return PartialWaterTrace::Clamped(wet_stop, use_swim_speed);
            }
            PartialWaterTrace::Reached((dst.0, dst.1, wet_dst_z), use_swim_speed)
        }
        (Some(start_sh), None) => {
            let start_sh_i = surface_to_i32(start_sh);
            let start_eff_z = cur.2.min(start_sh_i);
            let mut lo = 0.0_f64;
            let mut hi = 1.0_f64;
            for _ in 0..14 {
                let mid = (lo + hi) * 0.5;
                let (mx, my) = lerp_xy(mid);
                if is_shore_sample_wet(geo, water_zones, mx, my, start_sh_i, check_floor) {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            let (last_wet_x, last_wet_y) = lerp_xy(lo);
            let (first_dry_x, first_dry_y) = lerp_xy(hi);
            let wet_exit_sh = query_water_surface_height(
                geo,
                water_zones,
                last_wet_x,
                last_wet_y,
                start_sh_i,
                0,
            )
            .unwrap_or(start_sh);
            let wet_exit_z = surface_to_i32(wet_exit_sh);
            let wet_dist = horiz * lo;
            let dry_dist = horiz * (1.0 - hi);
            let use_swim_speed = wet_dist >= 16.0;
            if wet_dist >= 1.0 {
                let (wet_ok, wet_stop) = geo.walk_straight_floating_end(
                    (cur.0, cur.1, start_eff_z),
                    (last_wet_x, last_wet_y, wet_exit_z),
                    Some(start_sh.max(wet_exit_sh) + SHORE_FLOAT_SURFACE_EPS),
                );
                if !wet_ok {
                    let step_dist = (f64::from(wet_stop.0 - cur.0))
                        .hypot(f64::from(wet_stop.1 - cur.1));
                    if step_dist < 16.0 || geo.is_in_virtual_obstacle(wet_stop.0, wet_stop.1) {
                        return PartialWaterTrace::Rejected;
                    }
                    return PartialWaterTrace::Clamped(wet_stop, true);
                }
            }
            let first_dry_floor = if has_geo_to {
                geo.floor_z(first_dry_x, first_dry_y, end_cell_z)
                    .unwrap_or(end_cell_z)
            } else {
                dst.2
            };
            // Refuse climbing sheer cliffs or elevated piers straight out of the water.
            if has_geo_to
                && first_dry_floor
                    > wet_exit_z.saturating_add(l2_world_data::movement::PLAYER_MOVE_GEO_MAX_Z_DIFF)
            {
                let step_dist = (f64::from(last_wet_x - cur.0))
                    .hypot(f64::from(last_wet_y - cur.1));
                if step_dist < 16.0 || geo.is_in_virtual_obstacle(last_wet_x, last_wet_y) {
                    return PartialWaterTrace::Rejected;
                }
                return PartialWaterTrace::Clamped((last_wet_x, last_wet_y, wet_exit_z), true);
            }
            if has_geo_from && has_geo_to {
                let seam_sh = f64::from(wet_exit_z.max(first_dry_floor).saturating_add(32));
                let (seam_ok, _) = geo.walk_straight_floating_end(
                    (last_wet_x, last_wet_y, wet_exit_z),
                    (first_dry_x, first_dry_y, first_dry_floor),
                    Some(seam_sh),
                );
                if !seam_ok {
                    if let Some((dx, dy, dz)) = geo
                        .forward_dock_probe((last_wet_x, last_wet_y, wet_exit_z), dst, 128.0)
                        .filter(|&(dx, dy, dz)| {
                            dz <= wet_exit_z
                                .saturating_add(l2_world_data::movement::PLAYER_MOVE_GEO_MAX_Z_DIFF)
                                && !geo.is_in_virtual_obstacle(dx, dy)
                        })
                    {
                        let rem =
                            (f64::from(dst.0 - dx)).hypot(f64::from(dst.1 - dy));
                        if rem >= 1.0 {
                            let (dry_ok, dry_stop) = geo.walk_straight_end(
                                (dx, dy, dz),
                                (dst.0, dst.1, end_cell_z),
                            );
                            if dry_ok {
                                return PartialWaterTrace::Reached(
                                    (dst.0, dst.1, end_cell_z),
                                    use_swim_speed,
                                );
                            }
                            let step_dist = (f64::from(dry_stop.0 - cur.0))
                                .hypot(f64::from(dry_stop.1 - cur.1));
                            if step_dist >= 16.0
                                && !geo.is_in_virtual_obstacle(dry_stop.0, dry_stop.1)
                            {
                                return PartialWaterTrace::Clamped(dry_stop, use_swim_speed);
                            }
                        }
                        return PartialWaterTrace::Reached((dx, dy, dz), use_swim_speed);
                    }
                    let step_dist = (f64::from(last_wet_x - cur.0))
                        .hypot(f64::from(last_wet_y - cur.1));
                    if step_dist < 16.0 || geo.is_in_virtual_obstacle(last_wet_x, last_wet_y) {
                        return PartialWaterTrace::Rejected;
                    }
                    return PartialWaterTrace::Clamped((last_wet_x, last_wet_y, wet_exit_z), true);
                }
            }
            if has_geo_to && dry_dist >= 1.0 {
                let (dry_ok, dry_stop) = geo.walk_straight_end(
                    (first_dry_x, first_dry_y, first_dry_floor),
                    (dst.0, dst.1, end_cell_z),
                );
                if !dry_ok {
                    let dry_step = (f64::from(dry_stop.0 - first_dry_x))
                        .hypot(f64::from(dry_stop.1 - first_dry_y));
                    if dry_step < 16.0
                        && wet_dist >= 16.0
                        && !geo.is_in_virtual_obstacle(last_wet_x, last_wet_y)
                    {
                        return PartialWaterTrace::Clamped(
                            (last_wet_x, last_wet_y, wet_exit_z),
                            true,
                        );
                    }
                    let step_dist = (f64::from(dry_stop.0 - cur.0))
                        .hypot(f64::from(dry_stop.1 - cur.1));
                    if step_dist < 16.0 || geo.is_in_virtual_obstacle(dry_stop.0, dry_stop.1) {
                        return PartialWaterTrace::Rejected;
                    }
                    return PartialWaterTrace::Clamped(dry_stop, use_swim_speed);
                }
            }
            PartialWaterTrace::Reached((dst.0, dst.1, end_cell_z), use_swim_speed)
        }
        _ => PartialWaterTrace::Rejected,
    }
}

pub(super) fn start_player_move_to(
    state: &mut WorldState,
    conn_id: u64,
    dst_x: i32,
    dst_y: i32,
    dst_z: i32,
    water_zones: &[l2_world_data::zones::WaterZone],
    outbound: &mut Vec<OutboundCmd>,
) -> bool {
    let Some((
        char_id,
        run_speed,
        walk_speed,
        swim_speed,
        walking,
        was_in_water,
        prev_liquid,
        prev_head,
        neighbors,
    )) = state
        .sessions
        .get(&conn_id)
        .filter(|s| s.phase == ConnPhase::InWorld)
        .and_then(|s| {
            s.actor.as_ref().map(|a| {
                (
                    a.char_id,
                    a.run_speed,
                    a.walk_speed,
                    a.swim_speed,
                    s.walking,
                    s.in_water,
                    s.liquid_status,
                    a.head,
                    s.known_actors.iter().copied().collect::<Vec<_>>(),
                )
            })
        })
    else {
        return false;
    };

    let entity_id = char_id as u32;
    let Some(snap) = state.hot_world.get_entity(entity_id) else {
        return false;
    };
    if (snap.flags & FLAG_ALIVE) == 0
        || super::olympiad::is_in_olympiad_prep(state, char_id)
        || super::olympiad::is_spectator(state, char_id)
    {
        return false;
    }
    let cur_x = f64_to_i32(f64::from(snap.x));
    let cur_y = f64_to_i32(f64::from(snap.y));
    let cur_z = f64_to_i32(f64::from(snap.z));
    let actor_size = state
        .sessions
        .get(&conn_id)
        .and_then(|s| s.actor.as_ref())
        .map(|a| a.size)
        .unwrap_or(0.0);
    let eye_height = l2_geodata_core::head_height_for_size(actor_size);
    let is_flying = state.sessions.get(&conn_id).is_some_and(is_flying_mount);
    if is_flying {
        // Bound airborne probes to PLAYER_MOVE_GEO_MAX_DISTANCE so distant clicks
        // cannot trigger unbounded region loads, then enforce can_fly_at + PM_SlideMove.
        let (mut fly_dst_x, mut fly_dst_y, mut fly_dst_z) = (dst_x, dst_y, dst_z);
        let dist_3d = (f64::from(fly_dst_x - cur_x).powi(2)
            + f64::from(fly_dst_y - cur_y).powi(2)
            + f64::from(fly_dst_z - cur_z).powi(2))
        .sqrt();
        let max_dist = l2_world_data::movement::PLAYER_MOVE_GEO_MAX_DISTANCE;
        if dist_3d.is_finite() && dist_3d > max_dist {
            let scale = max_dist / dist_3d;
            fly_dst_x = cur_x.saturating_add(f64_to_i32(f64::from(fly_dst_x - cur_x) * scale));
            fly_dst_y = cur_y.saturating_add(f64_to_i32(f64::from(fly_dst_y - cur_y) * scale));
            fly_dst_z = cur_z.saturating_add(f64_to_i32(f64::from(fly_dst_z - cur_z) * scale));
        }
        if !state.geodata.can_fly_at(cur_x, cur_y, cur_z) {
            let fail = encode_action_failed();
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return false;
        }
        let Some((ex, ey, ez)) = validate_wyvern_step(
            &mut state.geodata,
            (cur_x, cur_y, cur_z),
            (fly_dst_x, fly_dst_y, fly_dst_z),
        ) else {
            let fail = encode_action_failed();
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return false;
        };
        fly_dst_x = ex;
        fly_dst_y = ey;
        fly_dst_z = ez;
        let new_head = compute_l2_heading(
            f64::from(fly_dst_x) - f64::from(cur_x),
            f64::from(fly_dst_y) - f64::from(cur_y),
            prev_head,
        );
        if let Some(actor) = state.sessions.get_mut(&conn_id).and_then(|s| s.actor.as_mut()) {
            actor.head = new_head;
        }
        cancel_player_attack_and_approach(state, conn_id);
        let move_speed = if walking { walk_speed } else { run_speed };
        let _ = state.hot_world.set_destination(
            entity_id,
            fly_dst_x as f32,
            fly_dst_y as f32,
            fly_dst_z as f32,
            move_speed as f32,
        );
        let move_pkt = encode_move_to_location(
            char_id as i32,
            fly_dst_x,
            fly_dst_y,
            fly_dst_z,
            cur_x,
            cur_y,
            cur_z,
        );
        queue_send(&mut state.sessions, conn_id, &move_pkt, outbound);
        for other_id in neighbors {
            if let Some(&other_conn) = state.char_to_conn.get(&other_id) {
                queue_send(&mut state.sessions, other_conn, &move_pkt, outbound);
            }
        }
        return true;
    }

    // Skip synchronous `.l2j` region loads only when distance exceeds the
    // geodata destination-check cap (`resolve_player_move_destination` ignores geo there).
    let move_dist = (f64::from(dst_x) - f64::from(cur_x)).hypot(f64::from(dst_y) - f64::from(cur_y));
    let within_geo_cap = move_dist.is_finite()
        && move_dist <= l2_world_data::movement::PLAYER_MOVE_GEO_MAX_DISTANCE;
    let has_geo_from = within_geo_cap && state.geodata.has_region_for(cur_x, cur_y);
    let has_geo_to = within_geo_cap && state.geodata.has_region_for(dst_x, dst_y);
    let start_floor_z = if has_geo_from {
        state.geodata.floor_z(cur_x, cur_y, cur_z)
    } else {
        None
    };
    let start_cell_z = start_floor_z.unwrap_or(cur_z);
    let end_floor_z = if has_geo_to {
        state.geodata.floor_z(dst_x, dst_y, dst_z)
    } else {
        None
    };
    let end_cell_z = end_floor_z.unwrap_or(dst_z);
    // Reject moves whose destination lies inside an in-memory virtual obstacle
    // (zero disk I/O, even for long moves or water) or, on land within the
    // geodata cap, on a closed cell (nswe == 0) or cliff-mismatched Z layer.
    // Water-zone destinations bypass only the 128-unit floor Z-delta check
    // (C4 water volumes routinely exceed 128 units depth) while still
    // rejecting closed wall cells (`nswe == 0`) and virtual obstacles; dry-land
    // destinations always enforce the 128-unit Z-delta even if `session.in_water`.
    let start_wet_prev = was_in_water || prev_liquid.is_wet();
    let start_water_surface = resolve_move_water_surface(
        &state.geodata,
        water_zones,
        cur_x,
        cur_y,
        cur_z,
        false,
        start_wet_prev || has_geo_from,
        start_floor_z,
    );
    let start_uses_l2g2_water =
        start_water_surface.is_some() && state.geodata.has_l2g2_water_volumes(cur_x, cur_y);
    let end_uses_l2g2_water = state.geodata.has_l2g2_water_volumes(dst_x, dst_y);
    let clamp_to_end_l2j_flag = start_uses_l2g2_water && !end_uses_l2g2_water;
    let end_water_surface = resolve_move_water_surface(
        &state.geodata,
        water_zones,
        dst_x,
        dst_y,
        dst_z,
        false,
        true,
        end_floor_z,
    );
    let start_in_water_zone = start_water_surface.is_some();
    let in_water_zone = end_water_surface.is_some();
    let both_in_water = start_in_water_zone && in_water_zone;
    let clamp_to_end_l2j_surface = clamp_to_end_l2j_flag && both_in_water;
    let ez = end_water_surface.map_or(dst_z, |end_sh| dst_z.min(surface_to_i32(end_sh)));
    let effective_dst_z = if end_uses_l2g2_water
        && let Some(end_sh) = end_water_surface
        && let Some(fz) = end_floor_z
        && fz <= surface_to_i32(end_sh)
        && (1..=L2G2_RAW_Z_SNAP_MAX_UP).contains(&(i64::from(fz) - i64::from(ez)))
    {
        fz
    } else {
        ez
    };
    let start_effective_z =
        start_water_surface.map_or(cur_z, |start_sh| cur_z.min(surface_to_i32(start_sh)));
    let start_liquid = if start_in_water_zone {
        liquid_status_at(
            &mut state.geodata,
            water_zones,
            prev_liquid,
            cur_x,
            cur_y,
            start_effective_z,
            eye_height,
        )
    } else {
        l2_geodata_core::LiquidStatus::Dry
    };
    let end_liquid = if in_water_zone {
        liquid_status_at(
            &mut state.geodata,
            water_zones,
            start_liquid,
            dst_x,
            dst_y,
            effective_dst_z,
            eye_height,
        )
    } else {
        l2_geodata_core::LiquidStatus::Dry
    };
    let swim_surface_height = match (start_water_surface, end_water_surface) {
        (Some(_), Some(end_sh)) if clamp_to_end_l2j_surface => Some(end_sh),
        (Some(start_sh), Some(end_sh)) => Some(start_sh.max(end_sh)),
        _ => None,
    };
    let max_z_diff = if in_water_zone { u32::MAX } else { 128 };
    let mut mid_slope_drop_dest: Option<(i32, i32, i32)> = None;
    if state.geodata.is_in_virtual_obstacle(dst_x, dst_y) {
        let fail = encode_action_failed();
        queue_send(&mut state.sessions, conn_id, &fail, outbound);
        return false;
    }
    if within_geo_cap
        && !state.geodata.is_walkable_stand_point_with_z_diff(
            dst_x,
            dst_y,
            effective_dst_z,
            max_z_diff,
        )
    {
        if has_geo_from && has_geo_to && !in_water_zone && !start_in_water_zone {
            let res = state.geodata.walk_straight_end_with_drops(
                (cur_x, cur_y, start_cell_z),
                (dst_x, dst_y, end_cell_z),
                true,
                true,
            );
            if res.reached && res.drop_used.is_some() {
                mid_slope_drop_dest = Some((
                    f64_to_i32(res.end_pos[0].round()),
                    f64_to_i32(res.end_pos[1].round()),
                    f64_to_i32(res.end_pos[2].round()),
                ));
            }
        }
        if mid_slope_drop_dest.is_none() {
            let fail = encode_action_failed();
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return false;
        }
    }

    let both_wading_only =
        both_in_water && !start_liquid.is_swimming() && !end_liquid.is_swimming();
    let mut use_swim_speed = both_in_water && end_liquid.is_swimming();
    let (mut dst_x, mut dst_y, mut dst_z) = (dst_x, dst_y, effective_dst_z);
    if let Some((lx, ly, lz)) = mid_slope_drop_dest {
        dst_x = lx;
        dst_y = ly;
        dst_z = lz;
    } else if has_geo_from && has_geo_to && start_in_water_zone != in_water_zone {
        match trace_partial_water_move(
            &mut state.geodata,
            water_zones,
            (cur_x, cur_y, cur_z),
            start_cell_z,
            (dst_x, dst_y, dst_z),
            end_cell_z,
            start_water_surface,
            end_water_surface,
            has_geo_from,
            has_geo_to,
        ) {
            PartialWaterTrace::Reached(end, swim) => {
                dst_x = end.0;
                dst_y = end.1;
                dst_z = end.2;
                use_swim_speed =
                    swim && (start_liquid.is_swimming() || end_liquid.is_swimming());
            }
            PartialWaterTrace::Clamped(stop, swim) => {
                dst_x = stop.0;
                dst_y = stop.1;
                dst_z = stop.2;
                use_swim_speed =
                    swim && (start_liquid.is_swimming() || end_liquid.is_swimming());
            }
            PartialWaterTrace::Rejected => {
                let fail = encode_action_failed();
                queue_send(&mut state.sessions, conn_id, &fail, outbound);
                return false;
            }
        }
    } else {
        let (can_walk_straight, clamped_end, used_drop) = if has_geo_from && has_geo_to {
            if both_in_water && !both_wading_only {
                let (ok, end) = state.geodata.walk_straight_floating_end(
                    (cur_x, cur_y, start_effective_z),
                    (dst_x, dst_y, dst_z),
                    swim_surface_height,
                );
                (ok, end, false)
            } else {
                let res = state.geodata.walk_straight_end_with_drops(
                    (cur_x, cur_y, start_cell_z),
                    (dst_x, dst_y, end_cell_z),
                    true,
                    true,
                );
                let end = (
                    f64_to_i32(res.end_pos[0].round()),
                    f64_to_i32(res.end_pos[1].round()),
                    f64_to_i32(res.end_pos[2].round()),
                );
                (res.reached, end, res.drop_used.is_some())
            }
        } else {
            (true, (dst_x, dst_y, dst_z), false)
        };
        if used_drop && can_walk_straight {
            dst_x = clamped_end.0;
            dst_y = clamped_end.1;
            dst_z = clamped_end.2;
        } else {
            let resolved = l2_world_data::movement::resolve_player_move_destination(
                &l2_world_data::movement::PlayerMoveDestInput {
                    from_x: cur_x,
                    from_y: cur_y,
                    from_z: cur_z,
                    to_x: dst_x,
                    to_y: dst_y,
                    dst_z: f64::from(if both_wading_only { end_cell_z } else { dst_z }),
                    // Only apply collision-height offset when geodata is loaded to snap back to floor_z;
                    // without `.l2j` regions or while swimming, adding `actor.size` floats actors upward.
                    size: if has_geo_from && has_geo_to && (!both_in_water || both_wading_only) {
                        actor_size
                    } else {
                        0.0
                    },
                    has_geo_from,
                    has_geo_to,
                    start_cell_z,
                    end_cell_z,
                    can_walk_straight,
                    flying: false,
                    state_water: false,
                    in_water: both_in_water && !both_wading_only,
                    boat: false,
                    boat_id: 0,
                },
            );
            dst_x = resolved.0;
            dst_y = resolved.1;
            dst_z = resolved.2;
        }
        if let Some(end_sh) = end_water_surface
            && !both_wading_only
        {
            dst_z = dst_z.min(surface_to_i32(end_sh));
        }
        // Clamp movement (dry-land/coastal `walk_straight_end` and underwater
        // `walk_straight_floating_end`) across solid geodata walls, closed doors, and
        // cliffs to the last valid cell.
        if has_geo_from && has_geo_to && !can_walk_straight {
            let (sx, sy, sz) = clamped_end;
            let step_dist =
                (f64::from(sx) - f64::from(cur_x)).hypot(f64::from(sy) - f64::from(cur_y));
            if step_dist < 16.0 || state.geodata.is_in_virtual_obstacle(sx, sy) {
                let fail = encode_action_failed();
                queue_send(&mut state.sessions, conn_id, &fail, outbound);
                return false;
            }
            dst_x = sx;
            dst_y = sy;
            dst_z = sz;
        } else if !within_geo_cap
            && move_dist.is_finite()
            && move_dist > 0.0
            && state.geodata.has_region_for(cur_x, cur_y)
        {
            // Cap long moves (>9900u) to the geodata probe distance and trace along the
            // ray so a distant click cannot bypass solid walls/cliffs on loaded terrain.
            let scale = l2_world_data::movement::PLAYER_MOVE_GEO_MAX_DISTANCE / move_dist;
            let probe_x =
                cur_x.saturating_add(f64_to_i32((f64::from(dst_x) - f64::from(cur_x)) * scale));
            let probe_y =
                cur_y.saturating_add(f64_to_i32((f64::from(dst_y) - f64::from(cur_y)) * scale));
            let probe_z =
                cur_z.saturating_add(f64_to_i32((f64::from(dst_z) - f64::from(cur_z)) * scale));
            let probe_has_geo = state.geodata.has_region_for(probe_x, probe_y);
            let probe_floor_z = if probe_has_geo {
                state.geodata.floor_z(probe_x, probe_y, probe_z)
            } else {
                None
            };
            let pcz = probe_floor_z.unwrap_or(cur_z);
            let probe_water_surface = resolve_move_water_surface(
                &state.geodata,
                water_zones,
                probe_x,
                probe_y,
                probe_z,
                false,
                true,
                probe_floor_z,
            );
            let scz = state.geodata.floor_z(cur_x, cur_y, cur_z).unwrap_or(cur_z);
            if start_in_water_zone && probe_water_surface.is_some() {
                let probe_sh = probe_water_surface.unwrap_or(0.0);
                let probe_dst_z = probe_z.min(surface_to_i32(probe_sh));
                let (reached, (sx, sy, sz)) = state.geodata.walk_straight_floating_end(
                    (cur_x, cur_y, start_effective_z),
                    (probe_x, probe_y, probe_dst_z),
                    probe_water_surface,
                );
                if !reached {
                    let step_dist =
                        (f64::from(sx) - f64::from(cur_x)).hypot(f64::from(sy) - f64::from(cur_y));
                    if step_dist < 16.0 || state.geodata.is_in_virtual_obstacle(sx, sy) {
                        let fail = encode_action_failed();
                        queue_send(&mut state.sessions, conn_id, &fail, outbound);
                        return false;
                    }
                    dst_x = sx;
                    dst_y = sy;
                    dst_z = sz;
                } else if state.geodata.is_in_virtual_obstacle(probe_x, probe_y) {
                    let fail = encode_action_failed();
                    queue_send(&mut state.sessions, conn_id, &fail, outbound);
                    return false;
                } else {
                    dst_x = probe_x;
                    dst_y = probe_y;
                    dst_z = probe_dst_z;
                }
                use_swim_speed = true;
            } else if start_in_water_zone != probe_water_surface.is_some() {
                match trace_partial_water_move(
                    &mut state.geodata,
                    water_zones,
                    (cur_x, cur_y, cur_z),
                    scz,
                    (probe_x, probe_y, probe_z),
                    pcz,
                    start_water_surface,
                    probe_water_surface,
                    true,
                    probe_has_geo,
                ) {
                    PartialWaterTrace::Reached(end, swim) => {
                        if state.geodata.is_in_virtual_obstacle(end.0, end.1) {
                            let fail = encode_action_failed();
                            queue_send(&mut state.sessions, conn_id, &fail, outbound);
                            return false;
                        }
                        dst_x = end.0;
                        dst_y = end.1;
                        dst_z = end.2;
                        use_swim_speed = swim;
                    }
                    PartialWaterTrace::Clamped(stop, swim) => {
                        dst_x = stop.0;
                        dst_y = stop.1;
                        dst_z = stop.2;
                        use_swim_speed = swim;
                    }
                    PartialWaterTrace::Rejected => {
                        let fail = encode_action_failed();
                        queue_send(&mut state.sessions, conn_id, &fail, outbound);
                        return false;
                    }
                }
            } else {
                let res = state.geodata.walk_straight_end_with_drops(
                    (cur_x, cur_y, scz),
                    (probe_x, probe_y, pcz),
                    true,
                    true,
                );
                let (sx, sy, sz) = (
                    f64_to_i32(res.end_pos[0].round()),
                    f64_to_i32(res.end_pos[1].round()),
                    f64_to_i32(res.end_pos[2].round()),
                );
                if !res.reached {
                    let step_dist =
                        (f64::from(sx) - f64::from(cur_x)).hypot(f64::from(sy) - f64::from(cur_y));
                    if step_dist < 16.0 || state.geodata.is_in_virtual_obstacle(sx, sy) {
                        let fail = encode_action_failed();
                        queue_send(&mut state.sessions, conn_id, &fail, outbound);
                        return false;
                    }
                    dst_x = sx;
                    dst_y = sy;
                    dst_z = sz;
                } else if state.geodata.is_in_virtual_obstacle(sx, sy) {
                    let fail = encode_action_failed();
                    queue_send(&mut state.sessions, conn_id, &fail, outbound);
                    return false;
                } else if res.drop_used.is_some() {
                    dst_x = sx;
                    dst_y = sy;
                    dst_z = sz;
                } else {
                    dst_x = probe_x;
                    dst_y = probe_y;
                    dst_z = pcz;
                }
            }
        }
    }

    let new_head = compute_l2_heading(
        f64::from(dst_x) - f64::from(cur_x),
        f64::from(dst_y) - f64::from(cur_y),
        prev_head,
    );
    if let Some(actor) = state.sessions.get_mut(&conn_id).and_then(|s| s.actor.as_mut()) {
        actor.head = new_head;
    }
    cancel_player_attack_and_approach(state, conn_id);

    let move_speed = if use_swim_speed && swim_speed > 0 {
        swim_speed
    } else if walking {
        walk_speed
    } else {
        run_speed
    };
    let _ = state.hot_world.set_destination(
        entity_id,
        dst_x as f32,
        dst_y as f32,
        dst_z as f32,
        move_speed as f32,
    );

    let move_pkt = encode_move_to_location(
        char_id as i32,
        dst_x,
        dst_y,
        dst_z,
        cur_x,
        cur_y,
        cur_z,
    );
    queue_send(&mut state.sessions, conn_id, &move_pkt, outbound);
    for other_id in neighbors {
        if let Some(&other_conn) = state.char_to_conn.get(&other_id) {
            queue_send(&mut state.sessions, other_conn, &move_pkt, outbound);
        }
    }
    true
}

impl GameRuntime {
    pub(super) fn on_move_to_location(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        dst_x: i32,
        dst_y: i32,
        dst_z: i32,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        // Fake Death blocks movement (EffectRestrictions.canMove).
        if super::toggle_skills::reject_fake_dead_action(state, conn_id, outbound) {
            return;
        }
        let now_ms = state.wall_clock.now_ms();
        let Some((char_id, is_blocked)) = ({
            let Some(s) = state
                .sessions
                .get_mut(&conn_id)
                .filter(|s| s.phase == ConnPhase::InWorld)
            else {
                return;
            };
            if s.pending_appear.is_some() || s.teleport_pending_until_ms > now_ms {
                return;
            }
            s.teleport_pending_until_ms = 0;
            s.actor.as_ref().map(|a| {
                let blocked = s.combat.active_cast.is_some()
                    || s.combat.swing_end_ms > now_ms
                    || a.seated
                    || a.private_store_type != 0;
                (a.char_id, blocked)
            })
        }) else {
            return;
        };

        // Land movement is blocked while aboard a scheduled boat; use 0x42/0x43/0x5c/0x5d.
        if state.sim.vehicles.boat_id_for_char(char_id) != 0 {
            let fail = encode_action_failed();
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return;
        }

        // C4 Weight Penalty Lv4 (skill 4270 immobile): movement is rejected
        // with ActionFailed, matching EffectRestrictions.canMove.
        if super::stat_sources::weight_penalty_blocks_move_for(state, conn_id) {
            let fail = encode_action_failed();
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return;
        }

        if !coords_within_world_bounds(dst_x, dst_y, dst_z) {
            let fail = encode_action_failed();
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return;
        }

        let entity_id = char_id as u32;
        let Some(snap) = state.hot_world.get_entity(entity_id) else {
            return;
        };
        if (snap.flags & FLAG_ALIVE) == 0 || super::olympiad::is_spectator(state, char_id) {
            let fail = encode_action_failed();
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return;
        }

        // C4 control/root/immobile disables locomotion; a rooted character is
        // refused a move request instead of walking out of the root.
        let impairments = state
            .sessions
            .get(&conn_id)
            .map(|s| super::effects::player_impairments(s, now_ms))
            .unwrap_or_default();
        if !l2_hot_combat_core::can_move(&impairments) {
            let fail = encode_action_failed();
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return;
        }

        if is_blocked {
            if let Some(session) = state.sessions.get_mut(&conn_id) {
                session.combat.repeat_target_id = None;
                session.combat.queued_skill = None;
                session.combat.queued_move = Some((dst_x, dst_y, dst_z));
            }
            let fail = encode_action_failed();
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return;
        }

        let cur_x = f64_to_i32(f64::from(snap.x));
        let cur_y = f64_to_i32(f64::from(snap.y));
        let cur_z = f64_to_i32(f64::from(snap.z));
        if start_player_move_to(
            state,
            conn_id,
            dst_x,
            dst_y,
            dst_z,
            &self.world_data.water_zones,
            outbound,
        ) {
            super::fishing::cancel_fishing(
                state,
                conn_id,
                "Fishing cancelled because you moved.",
                outbound,
            );
        }
        sync_water_state(
            &self.world_data,
            state,
            conn_id,
            cur_x,
            cur_y,
            cur_z,
            now_ms,
            outbound,
        );
        sync_environmental_zones(
            &self.world_data,
            &self.store,
            state,
            conn_id,
            cur_x,
            cur_y,
            cur_z,
            now_ms,
            outbound,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn on_stop_move(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        loc_x: i32,
        loc_y: i32,
        loc_z: i32,
        head: i32,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        let Some((char_id, neighbors)) = state
            .sessions
            .get(&conn_id)
            .filter(|s| s.phase == ConnPhase::InWorld)
            .and_then(|s| {
                s.actor
                    .as_ref()
                    .map(|a| (a.char_id, s.known_actors.iter().copied().collect::<Vec<_>>()))
            })
        else {
            return;
        };

        if !coords_within_world_bounds(loc_x, loc_y, loc_z) {
            let fail = encode_action_failed();
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return;
        }

        if super::vehicles::stop_move_in_vehicle_at_current(
            state,
            conn_id,
            char_id,
            head,
            outbound,
        ) {
            return;
        }

        let entity_id = char_id as u32;
        let Some(snap) = state.hot_world.get_entity(entity_id) else {
            return;
        };
        if (snap.flags & FLAG_ALIVE) == 0 || super::olympiad::is_spectator(state, char_id) {
            let fail = encode_action_failed();
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return;
        }
        let now_ms = state.wall_clock.now_ms();
        if let Some(session) = state.sessions.get_mut(&conn_id) {
            if session.pending_appear.is_some() || session.teleport_pending_until_ms > now_ms {
                return;
            }
            session.teleport_pending_until_ms = 0;
        }
        let cur_x = f64_to_i32(f64::from(snap.x));
        let cur_y = f64_to_i32(f64::from(snap.y));
        let cur_z = f64_to_i32(f64::from(snap.z));
        let (current_head, fake_dead, effects_can_move, seated, private_store, is_flying, state_water) =
            match state.sessions.get(&conn_id) {
                Some(session) => {
                    let actor = session.actor.as_ref();
                    (
                        actor.map_or(head, |a| a.head),
                        super::toggle_skills::is_fake_dead(session),
                        l2_hot_combat_core::can_move(&super::effects::player_impairments(
                            session, now_ms,
                        )),
                        actor.is_some_and(|a| a.seated),
                        actor.is_some_and(|a| a.private_store_type != 0),
                        is_flying_mount(session),
                        session.in_water,
                    )
                }
                None => return,
            };
        let weight_penalty_immobile =
            super::stat_sources::weight_penalty_blocks_move_for(state, conn_id);

        let _ = state.hot_world.stop_movement(entity_id);
        if let Some(session) = state.sessions.get_mut(&conn_id) {
            session.pickup_approach = None;
        }

        if fake_dead || !effects_can_move || seated || private_store || weight_penalty_immobile {
            let stop_pkt = encode_stop_move(char_id as i32, cur_x, cur_y, cur_z, current_head);
            queue_send(&mut state.sessions, conn_id, &stop_pkt, outbound);
            for other_id in neighbors {
                if let Some(&other_conn) = state.char_to_conn.get(&other_id) {
                    queue_send(&mut state.sessions, other_conn, &stop_pkt, outbound);
                }
            }
            return;
        }

        let (within_tol, _) = l2_world_data::movement::stop_move_tolerance_check(
            (cur_x, cur_y, cur_z),
            (loc_x, loc_y, loc_z),
        );

        let (stop_x, stop_y, stop_z, stop_head) = if within_tol {
            let mut accepted = Some((loc_x, loc_y, loc_z));
            if is_flying {
                accepted = validate_wyvern_step(
                    &mut state.geodata,
                    (cur_x, cur_y, cur_z),
                    (loc_x, loc_y, loc_z),
                );
            } else {
                if state.geodata.is_in_virtual_obstacle(loc_x, loc_y) {
                    accepted = None;
                } else {
                    let has_to_geo = state.geodata.has_region_for(loc_x, loc_y);
                    let has_from_geo = state.geodata.has_region_for(cur_x, cur_y);
                    let in_water_zone = is_point_in_water(
                        &mut state.geodata,
                        &self.world_data.water_zones,
                        loc_x,
                        loc_y,
                        loc_z,
                    );
                    if has_to_geo && !in_water_zone {
                        if let Some(floor_z) = state.geodata.floor_z(loc_x, loc_y, loc_z) {
                            let mut snapped_dry = false;
                            if !state_water {
                                match l2_world_data::movement::underground_snap(
                                    true,
                                    cur_z,
                                    loc_z,
                                    floor_z,
                                    effects_can_move,
                                ) {
                                    l2_world_data::movement::UndergroundSnapOutcome::Blocked {
                                        ..
                                    } => {
                                        accepted = None;
                                    }
                                    l2_world_data::movement::UndergroundSnapOutcome::Snapped {
                                        corrected_z,
                                    } => {
                                        accepted = Some((loc_x, loc_y, corrected_z));
                                        snapped_dry = true;
                                    }
                                    l2_world_data::movement::UndergroundSnapOutcome::NotApplicable
                                    | l2_world_data::movement::UndergroundSnapOutcome::NoSnap => {}
                                }
                            }
                            if !snapped_dry
                                && accepted.is_some()
                                && let Some(corrected_z) = snap_l2g2_dry_land_raw_z(
                                    &mut state.geodata,
                                    cur_z,
                                    loc_x,
                                    loc_y,
                                    loc_z,
                                    floor_z,
                                )
                            {
                                accepted = Some((loc_x, loc_y, corrected_z));
                            }
                        }
                    }
                    if let Some((ax, ay, az)) = accepted {
                        if has_from_geo && has_to_geo && !state_water && !in_water_zone {
                            let start_fz = state.geodata.floor_z(cur_x, cur_y, cur_z).unwrap_or(cur_z);
                            let end_fz = state.geodata.floor_z(ax, ay, az).unwrap_or(az);
                            let res = state.geodata.walk_straight_end_with_drops(
                                (cur_x, cur_y, start_fz),
                                (ax, ay, end_fz),
                                true,
                                true,
                            );
                            if !res.reached {
                                let end = (
                                    f64_to_i32(res.end_pos[0].round()),
                                    f64_to_i32(res.end_pos[1].round()),
                                    f64_to_i32(res.end_pos[2].round()),
                                );
                                let step_dist = (f64::from(end.0 - cur_x))
                                    .hypot(f64::from(end.1 - cur_y));
                                if step_dist < 16.0
                                    || state.geodata.is_in_virtual_obstacle(end.0, end.1)
                                {
                                    accepted = None;
                                } else {
                                    accepted = Some(end);
                                }
                            }
                        }
                    }
                }
            }
            if let Some((ax, ay, az)) = accepted {
                let _ = state
                    .hot_world
                    .set_position(entity_id, ax as f32, ay as f32, az as f32);
                state
                    .aoi_grid
                    .upsert(entity_id, f64::from(ax), f64::from(ay));
                if let Some(actor) = state.sessions.get_mut(&conn_id).and_then(|s| s.actor.as_mut()) {
                    actor.head = head;
                }
                (ax, ay, az, head)
            } else {
                (cur_x, cur_y, cur_z, current_head)
            }
        } else {
            (cur_x, cur_y, cur_z, current_head)
        };

        if !super::olympiad::is_spectating(state, char_id)
            && !super::olympiad::is_in_active_olympiad_match(state, char_id)
            && state.last_committed_pos.get(&char_id).copied() != Some((stop_x, stop_y, stop_z))
        {
            if let Ok(mut st) = self.store.lock() {
                let _ = st.record_location(char_id, stop_x, stop_y, stop_z, stop_head, true);
            }
            state
                .last_committed_pos
                .insert(char_id, (stop_x, stop_y, stop_z));
        }

        let stop_pkt = encode_stop_move(char_id as i32, stop_x, stop_y, stop_z, stop_head);
        queue_send(&mut state.sessions, conn_id, &stop_pkt, outbound);
        for other_id in neighbors {
            if let Some(&other_conn) = state.char_to_conn.get(&other_id) {
                queue_send(&mut state.sessions, other_conn, &stop_pkt, outbound);
            }
        }
        refresh_all_aoi(
            state,
            self.opts.aoi_radius,
            self.opts.show_monster_level,
            outbound,
        );
        sync_water_state(
            &self.world_data,
            state,
            conn_id,
            stop_x,
            stop_y,
            stop_z,
            now_ms,
            outbound,
        );
        sync_environmental_zones(
            &self.world_data,
            &self.store,
            state,
            conn_id,
            stop_x,
            stop_y,
            stop_z,
            now_ms,
            outbound,
        );
        if let Some((clan_id, hp_r, mp_r, cp_r)) = state
            .sessions
            .get(&conn_id)
            .and_then(|s| s.actor.as_ref())
            .map(|a| (a.clan_id, a.hp_regen_per_s, a.mp_regen_per_s, a.cp_regen_per_s))
        {
            super::clan_hall::sync_actor_clan_hall_regen_from_cache(
                state,
                char_id,
                clan_id,
                hp_r,
                mp_r,
                cp_r,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn on_validate_position(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        loc_x: i32,
        loc_y: i32,
        loc_z: i32,
        head: i32,
        vehicle_id: i32,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        let Some((char_id, current_head)) = state
            .sessions
            .get(&conn_id)
            .filter(|s| s.phase == ConnPhase::InWorld)
            .and_then(|s| s.actor.as_ref().map(|a| (a.char_id, a.head)))
        else {
            return;
        };

        // Olympiad spectators stay pinned at their stadium viewpoint without
        // mutating position or persisting stadium coordinates into SQLite.
        if super::olympiad::is_spectator(state, char_id) {
            return;
        }

        if !coords_within_world_bounds(loc_x, loc_y, loc_z) {
            let fail = encode_action_failed();
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return;
        }

        if super::vehicles::validate_position_in_vehicle(
            state,
            conn_id,
            char_id,
            current_head,
            outbound,
        ) {
            return;
        }

        let entity_id = char_id as u32;
        let Some(snap) = state.hot_world.get_entity(entity_id) else {
            return;
        };
        let cur_x = f64_to_i32(f64::from(snap.x));
        let cur_y = f64_to_i32(f64::from(snap.y));
        let cur_z = f64_to_i32(f64::from(snap.z));
        let now_ms = state.wall_clock.now_ms();

        // C4 `ValidatePosition.consume` pre-checks: teleport pending, immobile
        // (dead/seated/private store/Fake Death/root/disable/immobile effect and
        // the player Weight Penalty Lv4 `immobile` effect) and the fall cooldown.
        // `teleport_pending_until_ms` suppresses stale pre-teleport packets until
        // `Appeared` (`0x30`) arrives or the 1 s TTL expires; Wyvern mounts set
        // `flying = true`.
        let (
            teleport_pending,
            dead,
            fake_dead,
            effects_can_move,
            seated,
            private_store,
            falling_until_ms,
            is_flying,
        ) = match state.sessions.get_mut(&conn_id) {
            Some(session) => {
                let teleport_pending = if session.pending_appear.is_some()
                    || session.teleport_pending_until_ms > now_ms
                {
                    true
                } else {
                    session.teleport_pending_until_ms = 0;
                    false
                };
                let actor = session.actor.as_ref();
                (
                    teleport_pending,
                    (snap.flags & FLAG_ALIVE) == 0,
                    super::toggle_skills::is_fake_dead(session),
                    l2_hot_combat_core::can_move(&super::effects::player_impairments(
                        session, now_ms,
                    )),
                    actor.is_some_and(|a| a.seated),
                    actor.is_some_and(|a| a.private_store_type != 0),
                    session.falling_until_ms,
                    is_flying_mount(session),
                )
            }
            None => return,
        };
        let gates = l2_world_data::movement::ValidatePositionGates {
            teleport_pending,
            dead,
            fake_dead,
            effects_can_move,
            seated,
            private_store,
            weight_penalty_immobile:
                super::stat_sources::weight_penalty_blocks_move_for(state, conn_id),
            falling_until_ms,
            flying: is_flying,
        };
        match l2_world_data::movement::validate_position_decision(
            &gates,
            (cur_x, cur_y, cur_z),
            (loc_x, loc_y, loc_z),
            now_ms,
        ) {
            l2_world_data::movement::ValidatePositionDecision::Accept => {}
            l2_world_data::movement::ValidatePositionDecision::IgnoreTeleportPending
            | l2_world_data::movement::ValidatePositionDecision::FallingCooldown => return,
            l2_world_data::movement::ValidatePositionDecision::Immobile { send_stop } => {
                if !send_stop {
                    // Within 16 XY / 64 Z: a passive acknowledgement, not a new
                    // action; JS sends nothing (no ActionFailed).
                    return;
                }
                // `EffectRestrictions.stopMovement`: stop server movement and
                // broadcast StopMove at the authoritative position. An immobile
                // report never updates the position.
                let _ = state.hot_world.stop_movement(entity_id);
                let stop_pkt =
                    encode_stop_move(char_id as i32, cur_x, cur_y, cur_z, current_head);
                broadcast_to_player_and_viewers(state, conn_id, &stop_pkt, outbound);
                return;
            }
        }

        let (within_tol, _) = l2_world_data::movement::stop_move_tolerance_check(
            (cur_x, cur_y, cur_z),
            (loc_x, loc_y, loc_z),
        );

        let (has_geodata, target_x, target_y, target_z, step_accepted) = if within_tol {
            if is_flying {
                let Some((vx, vy, vz)) = validate_wyvern_step(
                    &mut state.geodata,
                    (cur_x, cur_y, cur_z),
                    (loc_x, loc_y, loc_z),
                ) else {
                    let _ = state.hot_world.stop_movement(entity_id);
                    let stop_pkt =
                        encode_stop_move(char_id as i32, cur_x, cur_y, cur_z, current_head);
                    broadcast_to_player_and_viewers(state, conn_id, &stop_pkt, outbound);
                    return;
                };
                (state.geodata.has_region_for(vx, vy), vx, vy, vz, true)
            } else {
                if state.geodata.is_in_virtual_obstacle(loc_x, loc_y) {
                    let _ = state.hot_world.stop_movement(entity_id);
                    let stop_pkt =
                        encode_stop_move(char_id as i32, cur_x, cur_y, cur_z, current_head);
                    broadcast_to_player_and_viewers(state, conn_id, &stop_pkt, outbound);
                    return;
                }
                let has_geodata = state.geodata.has_region_for(loc_x, loc_y);
                let has_from_geo = state.geodata.has_region_for(cur_x, cur_y);
                let state_water = state.sessions.get(&conn_id).is_some_and(|s| s.in_water);
                let in_water_zone = is_point_in_water(
                    &mut state.geodata,
                    &self.world_data.water_zones,
                    loc_x,
                    loc_y,
                    loc_z,
                );
                // Authoritative boat passengers returned early via `validate_position_in_vehicle`;
                // never trust client-supplied `vehicle_id` to skip underground validation.
                let _ = vehicle_id;
                let auth_vehicle_id = state.sim.vehicles.boat_id_for_char(char_id);
                let can_check = l2_world_data::movement::can_check_underground(
                    false,
                    state_water,
                    auth_vehicle_id > 0,
                    auth_vehicle_id,
                    has_geodata,
                    in_water_zone,
                );
                let snapped_z = if has_geodata && auth_vehicle_id == 0 && !in_water_zone {
                    if let Some(floor_z) = state.geodata.floor_z(loc_x, loc_y, loc_z) {
                        let mut out_z = None;
                        if can_check {
                            match l2_world_data::movement::underground_snap(
                                true,
                                cur_z,
                                loc_z,
                                floor_z,
                                effects_can_move,
                            ) {
                                l2_world_data::movement::UndergroundSnapOutcome::Blocked { .. } => {
                                    let _ = state.hot_world.stop_movement(entity_id);
                                    let stop_pkt = encode_stop_move(
                                        char_id as i32,
                                        cur_x,
                                        cur_y,
                                        cur_z,
                                        current_head,
                                    );
                                    broadcast_to_player_and_viewers(
                                        state, conn_id, &stop_pkt, outbound,
                                    );
                                    return;
                                }
                                l2_world_data::movement::UndergroundSnapOutcome::Snapped {
                                    corrected_z,
                                } => out_z = Some(corrected_z),
                                l2_world_data::movement::UndergroundSnapOutcome::NotApplicable
                                | l2_world_data::movement::UndergroundSnapOutcome::NoSnap => {}
                            }
                        }
                        out_z
                            .or_else(|| {
                                snap_l2g2_dry_land_raw_z(
                                    &mut state.geodata,
                                    cur_z,
                                    loc_x,
                                    loc_y,
                                    loc_z,
                                    floor_z,
                                )
                            })
                            .unwrap_or(loc_z)
                    } else {
                        loc_z
                    }
                } else {
                    loc_z
                };
                // Keep dry-land `ValidatePosition (0x48)` consistent with `Move (0x01/0x4c)`:
                // reject horizontal steps across `NO_POLY`, unapproved cliffs, closed doors,
                // or upward climbs when `walk_straight_end_with_drops(..., true, true)` fails,
                // while allowing smooth mid-slide progress toward an active server destination.
                let horiz = f64::from(loc_x - cur_x).hypot(f64::from(loc_y - cur_y));
                let mut accepted = true;
                if auth_vehicle_id == 0
                    && !state_water
                    && !in_water_zone
                    && has_from_geo
                    && has_geodata
                    && horiz > 16.0
                    && state.geodata.has_l2g2_navmesh(cur_x, cur_y)
                {
                    let start_fz = state.geodata.floor_z(cur_x, cur_y, cur_z).unwrap_or(cur_z);
                    let end_fz = state
                        .geodata
                        .floor_z(loc_x, loc_y, snapped_z)
                        .unwrap_or(snapped_z);
                    let res = state.geodata.walk_straight_end_with_drops(
                        (cur_x, cur_y, start_fz),
                        (loc_x, loc_y, end_fz),
                        true,
                        true,
                    );
                    if !res.reached {
                        let moving_along_approved_dest = (snap.flags & FLAG_MOVING) != 0
                            && i64::from(snapped_z) <= i64::from(cur_z) + GROUNDED_FLOOR_TOLERANCE_U
                            && !state
                                .geodata
                                .dynamic_barriers_block_segment(
                                    (cur_x, cur_y, cur_z),
                                    (loc_x, loc_y, snapped_z),
                                )
                            && {
                                let dest_x = f64::from(snap.dest_x);
                                let dest_y = f64::from(snap.dest_y);
                                let abx = dest_x - f64::from(cur_x);
                                let aby = dest_y - f64::from(cur_y);
                                let ab_len_sq = abx * abx + aby * aby;
                                let t = if ab_len_sq > 1e-6 {
                                    (((f64::from(loc_x) - f64::from(cur_x)) * abx
                                        + (f64::from(loc_y) - f64::from(cur_y)) * aby)
                                        / ab_len_sq)
                                        .clamp(0.0, 1.0)
                                } else {
                                    0.0
                                };
                                let px = f64::from(cur_x) + abx * t;
                                let py = f64::from(cur_y) + aby * t;
                                let seg_dist =
                                    (f64::from(loc_x) - px).hypot(f64::from(loc_y) - py);
                                let cur_to_dest =
                                    (dest_x - f64::from(cur_x)).hypot(dest_y - f64::from(cur_y));
                                let loc_to_dest =
                                    (dest_x - f64::from(loc_x)).hypot(dest_y - f64::from(loc_y));
                                seg_dist <= 48.0 && loc_to_dest <= cur_to_dest + 8.0
                            };
                        if !moving_along_approved_dest {
                            accepted = false;
                        }
                    }
                }
                (has_geodata, loc_x, loc_y, snapped_z, accepted)
            }
        } else {
            (false, loc_x, loc_y, loc_z, false)
        };

        let (reply_x, reply_y, reply_z) = if step_accepted {
            let _ = state.hot_world.set_position(
                entity_id,
                target_x as f32,
                target_y as f32,
                target_z as f32,
            );
            state
                .aoi_grid
                .upsert(entity_id, f64::from(target_x), f64::from(target_y));
            if let Some(actor) = state.sessions.get_mut(&conn_id).and_then(|s| s.actor.as_mut()) {
                actor.head = head;
            }
            let moved_far = match state.last_committed_pos.get(&char_id).copied() {
                Some((px, py, pz)) => {
                    l2_world_data::movement::dist_sq_3d((px, py, pz), (target_x, target_y, target_z))
                        >= DURABLE_MOVE_STEP_SQ
                }
                None => true,
            };
            if moved_far
                && !super::olympiad::is_spectating(state, char_id)
                && !super::olympiad::is_in_active_olympiad_match(state, char_id)
            {
                if let Ok(mut st) = self.store.lock() {
                    if st
                        .record_location(char_id, target_x, target_y, target_z, head, false)
                        .is_ok()
                    {
                        state
                            .last_committed_pos
                            .insert(char_id, (target_x, target_y, target_z));
                    }
                }
            }
            (target_x, target_y, target_z)
        } else {
            (cur_x, cur_y, cur_z)
        };

        // Update liquid state BEFORE fall evaluation so plunging into deep water
        // transitions into swim/submerge first and skips fall damage cleanly.
        sync_water_state(
            &self.world_data,
            state,
            conn_id,
            reply_x,
            reply_y,
            reply_z,
            now_ms,
            outbound,
        );

        if step_accepted {
            if is_flying {
                if let Some(session) = state.sessions.get_mut(&conn_id) {
                    session.fall_start_z = None;
                }
            } else {
                let landing_col = water_column_at(
                    &mut state.geodata,
                    &self.world_data.water_zones,
                    reply_x,
                    reply_y,
                    reply_z,
                );
                let deep_water_immune = landing_col.is_some_and(|col| {
                    (reply_z as f32) <= col.surface_server
                        && col.depth_u() > l2_geodata_core::SWIM_DEPTH_ENTER_U
                });
                let floor_z = if has_geodata {
                    state.geodata.floor_z(reply_x, reply_y, reply_z)
                } else {
                    None
                };
                let grounded_walkable = has_geodata
                    && !deep_water_immune
                    && floor_z.is_some_and(|fz| {
                        (i64::from(reply_z) - i64::from(fz)).abs() <= GROUNDED_FLOOR_TOLERANCE_U
                            && state.geodata.is_walkable_stand_point_with_z_diff(
                                reply_x,
                                reply_y,
                                fz,
                                u32::MAX,
                            )
                    });
                let fall_params = state.sessions.get(&conn_id).and_then(|s| {
                    let a = s.actor.as_ref()?;
                    let (area_mul, area_diff) =
                        super::effects::player_area_damage_modifiers(s, now_ms);
                    let allow_hp = l2_hot_combat_core::can_change_hp(
                        &super::effects::player_impairments(s, now_ms),
                    );
                    Some((
                        a.combat.fall_add,
                        a.combat.fall_mul,
                        area_mul,
                        area_diff,
                        allow_hp,
                        s.falling_until_ms,
                        s.fall_start_z,
                    ))
                });
                if let (
                    Some((
                        fall_add,
                        fall_mul,
                        area_mul,
                        area_diff,
                        allow_hp,
                        falling_until_ms,
                        fall_start_z,
                    )),
                    Some(cur_snap),
                ) = (fall_params, state.hot_world.get_entity(entity_id))
                {
                    let is_dead = (cur_snap.flags & FLAG_ALIVE) == 0;
                    if is_dead || deep_water_immune || !has_geodata {
                        if let Some(session) = state.sessions.get_mut(&conn_id) {
                            session.fall_start_z = None;
                        }
                    } else {
                        let prev_fall_z = fall_start_z.unwrap_or(cur_z);
                        let drop_exceeds_threshold =
                            i64::from(prev_fall_z) - i64::from(reply_z)
                                > i64::from(l2_world_data::movement::FALL_HEIGHT);
                        let defer_for_deep_water_below = !grounded_walkable
                            && has_geodata
                            && drop_exceeds_threshold
                            && floor_z.is_some_and(|fz| {
                                fz < reply_z
                                    && water_column_at(
                                        &mut state.geodata,
                                        &self.world_data.water_zones,
                                        reply_x,
                                        reply_y,
                                        fz,
                                    )
                                    .is_some_and(|col| {
                                        col.depth_u() > l2_geodata_core::SWIM_DEPTH_ENTER_U
                                    })
                            });
                        let fall_outcome = if defer_for_deep_water_below {
                            l2_world_data::movement::FallOutcome::Inactive
                        } else {
                            l2_world_data::movement::evaluate_fall_with_area_damage(
                                &l2_world_data::movement::FallInput {
                                    previous_z: prev_fall_z,
                                    next_z: reply_z,
                                    max_hp: f64::from(cur_snap.max_hp),
                                    current_hp: f64::from(cur_snap.hp),
                                    fall_add,
                                    fall_mul,
                                    has_geodata,
                                    dead: false,
                                    flying: false,
                                    falling_until_ms,
                                    now_ms,
                                },
                                area_mul,
                                area_diff,
                            )
                        };
                        match fall_outcome {
                            l2_world_data::movement::FallOutcome::Fall {
                                damage,
                                hp_after,
                                system_message_296,
                                cooldown_until_ms,
                            } => {
                                if let Some(session) = state.sessions.get_mut(&conn_id) {
                                    session.falling_until_ms = cooldown_until_ms;
                                    session.fall_start_z = None;
                                }
                                if !allow_hp {
                                    // `p_block_getdamage` (`block_hp`) prevents fall HP loss and hit notice.
                                } else {
                                    let new_hp = hp_after.max(0.0) as f32;
                                    if (new_hp - cur_snap.hp).abs() > f32::EPSILON {
                                        let _ = state.hot_world.set_vitals(
                                            entity_id,
                                            new_hp,
                                            cur_snap.max_hp,
                                            cur_snap.mp,
                                            cur_snap.max_mp,
                                            cur_snap.cp,
                                            cur_snap.max_cp,
                                        );
                                        let status_pkt = build_vitals_status_update(
                                            char_id as i32,
                                            f64::from(new_hp),
                                            f64::from(cur_snap.max_hp),
                                            f64::from(cur_snap.mp),
                                            f64::from(cur_snap.max_mp),
                                            f64::from(cur_snap.cp),
                                            f64::from(cur_snap.max_cp),
                                        );
                                        queue_send(&mut state.sessions, conn_id, &status_pkt, outbound);
                                        super::items::refresh_player_conditional_stats_after_hp_change(
                                            &self.world_data,
                                            &self.store,
                                            state,
                                            conn_id,
                                            super::items::HpRefreshChange {
                                                old_hp: f64::from(cur_snap.hp),
                                                new_hp: f64::from(new_hp),
                                                send_status_update: false,
                                            },
                                            outbound,
                                        );
                                    }
                                    if system_message_296 {
                                        let msg_pkt = encode_console_text(
                                            CONSOLE_FALL_DAMAGE,
                                            &[ConsoleParam::Int {
                                                kind: 1,
                                                value: damage.clamp(0, i64::from(i32::MAX)) as i32,
                                            }],
                                        );
                                        queue_send(&mut state.sessions, conn_id, &msg_pkt, outbound);
                                    }
                                }
                            }
                            l2_world_data::movement::FallOutcome::Cooldown => {
                                if grounded_walkable
                                    && let Some(session) = state.sessions.get_mut(&conn_id)
                                {
                                    session.fall_start_z = None;
                                }
                            }
                            l2_world_data::movement::FallOutcome::Inactive => {
                                if let Some(session) = state.sessions.get_mut(&conn_id) {
                                    if grounded_walkable {
                                        session.fall_start_z = None;
                                    } else if reply_z < cur_z {
                                        session.fall_start_z = Some(prev_fall_z);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let reply_head = if step_accepted { head } else { current_head };
        let pkt = encode_validate_location(char_id as i32, reply_x, reply_y, reply_z, reply_head);
        queue_send(&mut state.sessions, conn_id, &pkt, outbound);
        sync_environmental_zones(
            &self.world_data,
            &self.store,
            state,
            conn_id,
            reply_x,
            reply_y,
            reply_z,
            now_ms,
            outbound,
        );
        if let Some((clan_id, hp_r, mp_r, cp_r)) = state
            .sessions
            .get(&conn_id)
            .and_then(|s| s.actor.as_ref())
            .map(|a| (a.clan_id, a.hp_regen_per_s, a.mp_regen_per_s, a.cp_regen_per_s))
        {
            super::clan_hall::sync_actor_clan_hall_regen_from_cache(
                state,
                char_id,
                clan_id,
                hp_r,
                mp_r,
                cp_r,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_to_location_wires_geodata_floor_wall_block_and_actor_size() {
        let mut geo = geodata::NativeGeodata::new(std::path::PathBuf::new());
        let (idx, bytes) = geodata::NativeGeodata::test_region_with_wall_block(-200, 200, 300, 100);
        geo.register_test_region(20, 18, idx, bytes).unwrap();
        // Clear line on y=400 stays walkable; line through wall at (300, 100) is blocked.
        assert!(geo.has_region_for(100, 100));
        assert_eq!(geo.floor_z(100, 100, -180), Some(-200));
        assert!(!geo.can_walk_straight((100, 100, -200), (500, 100, -200)));
        assert!(geo.can_walk_straight((100, 400, -200), (500, 400, -200)));
        // Blocked straight line leaves `to_z = dst_z + size` (-177) unchanged;
        // clear straight line snaps destination Z to geodata floor `end_cell_z` (-200).
        let blocked = l2_world_data::movement::resolve_player_move_destination(
            &l2_world_data::movement::PlayerMoveDestInput {
                from_x: 100,
                from_y: 100,
                from_z: -200,
                to_x: 500,
                to_y: 100,
                dst_z: -200.0,
                size: 23.0,
                has_geo_from: true,
                has_geo_to: true,
                start_cell_z: -200,
                end_cell_z: -200,
                can_walk_straight: false,
                flying: false,
                state_water: false,
                in_water: false,
                boat: false,
                boat_id: 0,
            },
        );
        assert_eq!(blocked, (500, 100, -177));
        let clear = l2_world_data::movement::resolve_player_move_destination(
            &l2_world_data::movement::PlayerMoveDestInput {
                from_x: 100,
                from_y: 400,
                from_z: -200,
                to_x: 500,
                to_y: 400,
                dst_z: -200.0,
                size: 23.0,
                has_geo_from: true,
                has_geo_to: true,
                start_cell_z: -200,
                end_cell_z: -200,
                can_walk_straight: true,
                flying: false,
                state_water: false,
                in_water: false,
                boat: false,
                boat_id: 0,
            },
        );
        assert_eq!(clear, (500, 400, -200));
    }

    #[test]
    fn start_player_move_to_rejects_obelisk_and_cliff_z_with_positive_control() {
        let data_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let world_data =
            Arc::new(LoadedWorldData::load_from_dir(&data_dir).expect("load real data dir"));
        let temp = super::super::tests::TempDirGuard::new("move_stand_point");
        let (mut store, _) = WorldStore::open(&temp.path.join("world.sqlite")).unwrap();
        store.set_world_data(Arc::clone(&world_data));
        store.ensure_account("headless_1", "test").unwrap();
        let ch = store
            .create_character(NewCharacterSpec {
                username: "headless_1".to_string(),
                name: "HeadlessMover".to_string(),
                class_id: 0,
                race: 0,
                sex: 0,
                face: 0,
                hair: 0,
                hair_color: 0,
                level: 1,
                hp: 80.0,
                max_hp: 80.0,
                mp: 30.0,
                max_mp: 30.0,
                cp: 32.0,
                max_cp: 32.0,
                loc_x: -84_600,
                loc_y: 244_300,
                loc_z: -3_730,
                starter_items: vec![],
                starter_skills: vec![],
                starter_shortcuts: vec![],
            })
            .unwrap();
        let char_id = ch.id;
        let (_, view) = build_user_info_and_view(&ch, &world_data, 0);

        let wall_clock = WallClock::new();
        let start_ms = wall_clock.now_ms();
        let mut state = WorldState {
            sim: WorldSim::default(),
            sessions: HashMap::new(),
            char_to_conn: HashMap::new(),
            hot_world: HotWorldEngine::new(DEFAULT_SPATIAL_CELL_SIZE).unwrap(),
            aoi_grid: SpatialGrid2D::new(DEFAULT_SPATIAL_CELL_SIZE).unwrap(),
            npc_world: NpcWorld::new(start_ms),
            ground_items: GroundItemWorld::new(),
            geodata: geodata::NativeGeodata::new(std::path::PathBuf::new()),
            arena_duel: None,
            clock: MultiRateClock::new(start_ms),
            wall_clock,
            tick_count: 0,
            last_committed_pos: HashMap::new(),
            last_checkpoint_ms: start_ms,
            closing: false,
            scratch_combat_conns: Vec::new(),
            aoi_online_scratch: Vec::new(),
            aoi_scratch_ids: Vec::new(),
            aoi_desired_actors: HashSet::new(),
            aoi_desired_npcs: HashSet::new(),
            aoi_desired_ground_items: HashSet::new(),
            aoi_arrived_actors: Vec::new(),
            aoi_departed_actors: Vec::new(),
            aoi_arrived_npcs: Vec::new(),
            aoi_departed_npcs: Vec::new(),
            aoi_arrived_ground_items: Vec::new(),
            aoi_departed_ground_items: Vec::new(),
        };
        let conn_id = 7u64;
        let mut sess = ConnSession::new([0u8; 8]);
        sess.phase = ConnPhase::InWorld;
        sess.username = Some("headless_1".to_string());
        sess.selected_char_id = Some(char_id);
        sess.actor = Some(view);
        state.sessions.insert(conn_id, sess);
        state.char_to_conn.insert(char_id, conn_id);
        let _ = state.hot_world.upsert_entity(EntitySpec {
            entity_id: char_id as u32,
            flags: FLAG_ALIVE | FLAG_REAL_PLAYER,
            hp: 80.0,
            max_hp: 80.0,
            mp: 30.0,
            max_mp: 30.0,
            cp: 32.0,
            max_cp: 32.0,
            hp_regen: 2.0,
            mp_regen: 1.0,
            cp_regen: 1.0,
            x: -84_600.0,
            y: 244_300.0,
            z: -3_730.0,
            move_speed: 120.0,
            aggro_radius: 0.0,
            aggro_eligible_at_ms: 0,
            lod_tier: 0,
        });

        let opcode_of = |cmds: &[OutboundCmd]| -> Vec<u8> {
            cmds.iter()
                .filter_map(|c| match c {
                    OutboundCmd::Send(_, frame) => unframe_body(frame).ok().and_then(|b| b.first().copied()),
                    _ => None,
                })
                .collect()
        };

        // 1. Move straight into Talking Island Center Obelisk (17_25) -> ActionFailed (0x25), no MoveToLocation (0x01).
        let mut out_obs = Vec::new();
        let accepted_obs = start_player_move_to(
            &mut state,
            conn_id,
            -84_260,
            242_980,
            -3_730,
            &[],
            &mut out_obs,
        );
        let ops_obs = opcode_of(&out_obs);
        assert!(!accepted_obs);
        assert!(ops_obs.contains(&0x25), "expected ActionFailed for obelisk move, got {ops_obs:?}");
        assert!(!ops_obs.contains(&0x01), "must not emit MoveToLocation into obelisk");

        // 2. Positive control: open TI plaza move succeeds with MoveToLocation (0x01).
        let mut out_ok = Vec::new();
        let accepted_ok = start_player_move_to(
            &mut state,
            conn_id,
            -84_500,
            244_300,
            -3_730,
            &[],
            &mut out_ok,
        );
        let ops_ok = opcode_of(&out_ok);
        assert!(accepted_ok);
        assert!(ops_ok.contains(&0x01) && !ops_ok.contains(&0x25), "expected MoveToLocation for open TI plaza, got {ops_ok:?}");

        // 3. Loaded flat region (20, 18) at z = -200: cliff-mismatched dst_z = +200 rejected; z = -200 allowed.
        let (idx, bytes) = geodata::NativeGeodata::test_region_with_wall_block(-200, 200, 900, 900);
        state.geodata.register_test_region(20, 18, idx, bytes).unwrap();
        let _ = state.hot_world.set_position(char_id as u32, 100.0, 100.0, -200.0);

        let mut out_cliff = Vec::new();
        let accepted_cliff = start_player_move_to(&mut state, conn_id, 200, 100, 200, &[], &mut out_cliff);
        let ops_cliff = opcode_of(&out_cliff);
        assert!(!accepted_cliff);
        assert!(ops_cliff.contains(&0x25) && !ops_cliff.contains(&0x01), "expected ActionFailed for cliff Z mismatch, got {ops_cliff:?}");

        let mut out_flat = Vec::new();
        let accepted_flat = start_player_move_to(&mut state, conn_id, 200, 100, -200, &[], &mut out_flat);
        let ops_flat = opcode_of(&out_flat);
        assert!(accepted_flat);
        assert!(ops_flat.contains(&0x01) && !ops_flat.contains(&0x25), "expected MoveToLocation on valid loaded floor, got {ops_flat:?}");

        // 4. Deep-water positive control + closed-wall negative control:
        //    Inside a WaterZone, seabed Z = -200 vs surface click dst_z = +400 (>128)
        //    must succeed on an open cell, while a complex block cell with nswe == 0
        //    at (600, 600) inside the same WaterZone must still be rejected.
        {
            let mut idx_w = vec![0i32; 256 * 256];
            let fz = (-200i16).to_le_bytes();
            let mut bytes_w = vec![0u8, fz[0], fz[1]];
            let wall_off = bytes_w.len() as i32;
            bytes_w.push(1u8); // complex block
            let raw_closed = (((-200i16) << 1) as u16) & 0xfff0; // exact z = -200, nswe = 0
            for _ in 0..64 {
                bytes_w.extend_from_slice(&raw_closed.to_le_bytes());
            }
            let bx = (600i32.rem_euclid(32768) >> 7) as usize;
            let by = (600i32.rem_euclid(32768) >> 7) as usize;
            idx_w[(bx << 8) + by] = wall_off;
            state.geodata.register_test_region(20, 18, idx_w, bytes_w).unwrap();
        }
        let deep_water = [l2_world_data::zones::WaterZone {
            id: 1,
            shape: l2_world_data::zones::WaterZoneShape::Cuboid,
            min_x: 0,
            max_x: 1000,
            min_y: 0,
            max_y: 1000,
            min_z: -500,
            max_z: 600,
        }];
        let mut out_water = Vec::new();
        let accepted_water = start_player_move_to(
            &mut state,
            conn_id,
            200,
            100,
            400,
            &deep_water,
            &mut out_water,
        );
        let ops_water = opcode_of(&out_water);
        assert!(accepted_water);
        assert!(ops_water.contains(&0x01) && !ops_water.contains(&0x25), "deep water move must not be blocked, got {ops_water:?}");

        let mut out_water_wall = Vec::new();
        let accepted_water_wall = start_player_move_to(
            &mut state,
            conn_id,
            600,
            600,
            -200,
            &deep_water,
            &mut out_water_wall,
        );
        let ops_water_wall = opcode_of(&out_water_wall);
        assert!(!accepted_water_wall, "closed nswe==0 cell inside WaterZone must be rejected");
        assert!(ops_water_wall.contains(&0x25) && !ops_water_wall.contains(&0x01), "expected ActionFailed for closed water wall, got {ops_water_wall:?}");

        // Dry-land cliff destination is rejected even when session.in_water is true.
        state.sessions.get_mut(&conn_id).unwrap().in_water = true;
        let mut out_swim = Vec::new();
        let accepted_swim = start_player_move_to(&mut state, conn_id, 200, 100, 400, &[], &mut out_swim);
        let ops_swim = opcode_of(&out_swim);
        assert!(!accepted_swim, "dry-land cliff move must be rejected even if session.in_water");
        assert!(ops_swim.contains(&0x25) && !ops_swim.contains(&0x01), "expected ActionFailed for dry-land cliff while swimming, got {ops_swim:?}");
        state.sessions.get_mut(&conn_id).unwrap().in_water = false;

        // 5. Long move (>9900 units) into Talking Island obelisk is still rejected with zero disk load.
        let _ = state.hot_world.set_position(char_id as u32, -84_260.0, 260_000.0, -3_730.0);
        let mut out_far = Vec::new();
        let accepted_far = start_player_move_to(
            &mut state,
            conn_id,
            -84_260,
            242_980,
            -3_730,
            &[],
            &mut out_far,
        );
        let ops_far = opcode_of(&out_far);
        assert!(!accepted_far);
        assert!(ops_far.contains(&0x25) && !ops_far.contains(&0x01), "long obelisk move must be rejected, got {ops_far:?}");

        // 6. Wall-traversal clamping on dry land: moving across wall block at (300, 100) clamps before x=300;
        //    clear path on y=400 reaches x=500.
        let (idx_wall, bytes_wall) = geodata::NativeGeodata::test_region_with_wall_block(-200, 200, 300, 100);
        state.geodata.register_test_region(20, 18, idx_wall, bytes_wall).unwrap();
        let _ = state.hot_world.set_position(char_id as u32, 100.0, 100.0, -200.0);
        let mut out_wall = Vec::new();
        let accepted_wall = start_player_move_to(&mut state, conn_id, 500, 100, -200, &[], &mut out_wall);
        let move_wall_dest = out_wall.iter().find_map(|cmd| {
            let OutboundCmd::Send(_, frame) = cmd else { return None };
            let body = l2_c4_protocol::unframe_body(frame).ok()?;
            (body.first() == Some(&0x01) && body.len() >= 17).then(|| {
                i32::from_le_bytes([body[5], body[6], body[7], body[8]])
            })
        });
        assert!(accepted_wall, "approach up to wall clamps cleanly");
        assert!(
            move_wall_dest.is_some_and(|to_x| to_x > 100 && to_x < 256),
            "move across wall block must clamp before block x=256, got {move_wall_dest:?}"
        );
        let _ = state.hot_world.set_position(char_id as u32, 100.0, 400.0, -200.0);
        let mut out_clear = Vec::new();
        let accepted_clear = start_player_move_to(&mut state, conn_id, 500, 400, -200, &[], &mut out_clear);
        let move_clear_dest = out_clear.iter().find_map(|cmd| {
            let OutboundCmd::Send(_, frame) = cmd else { return None };
            let body = l2_c4_protocol::unframe_body(frame).ok()?;
            (body.first() == Some(&0x01) && body.len() >= 17).then(|| {
                i32::from_le_bytes([body[5], body[6], body[7], body[8]])
            })
        });
        assert!(accepted_clear);
        assert_eq!(move_clear_dest, Some(500), "open positive control must reach full x=500");

        // 7. Long move (>9900u) across loaded wall block still clamps before block x=256.
        let _ = state.hot_world.set_position(char_id as u32, 100.0, 100.0, -200.0);
        let mut out_long_wall = Vec::new();
        let accepted_long_wall =
            start_player_move_to(&mut state, conn_id, 12_000, 100, -200, &[], &mut out_long_wall);
        let move_long_dest = out_long_wall.iter().find_map(|cmd| {
            let OutboundCmd::Send(_, frame) = cmd else { return None };
            let body = l2_c4_protocol::unframe_body(frame).ok()?;
            (body.first() == Some(&0x01) && body.len() >= 17).then(|| {
                i32::from_le_bytes([body[5], body[6], body[7], body[8]])
            })
        });
        assert!(accepted_long_wall, "long move across wall must clamp cleanly");
        assert!(
            move_long_dest.is_some_and(|to_x| to_x > 100 && to_x < 256),
            "long move across wall must clamp before x=256, got {move_long_dest:?}"
        );

        // 8. Dry-land-to-water move across solid wall block clamps before x=256.
        let coastal_water = [l2_world_data::zones::WaterZone {
            id: 2,
            shape: l2_world_data::zones::WaterZoneShape::Cuboid,
            min_x: 400,
            max_x: 1000,
            min_y: 0,
            max_y: 1000,
            min_z: -500,
            max_z: 600,
        }];
        let _ = state.hot_world.set_position(char_id as u32, 100.0, 100.0, -200.0);
        let mut out_coast = Vec::new();
        let accepted_coast = start_player_move_to(
            &mut state,
            conn_id,
            500,
            100,
            -200,
            &coastal_water,
            &mut out_coast,
        );
        let move_coast_dest = out_coast.iter().find_map(|cmd| {
            let OutboundCmd::Send(_, frame) = cmd else { return None };
            let body = l2_c4_protocol::unframe_body(frame).ok()?;
            (body.first() == Some(&0x01) && body.len() >= 17).then(|| {
                i32::from_le_bytes([body[5], body[6], body[7], body[8]])
            })
        });
        assert!(accepted_coast, "dry-land-to-water move across wall must clamp cleanly");
        assert!(
            move_coast_dest.is_some_and(|to_x| to_x > 100 && to_x < 256),
            "dry-land-to-water move across wall must clamp before x=256, got {move_coast_dest:?}"
        );

        // 9. Long move (>9900u) whose 9900u probe lands inside Talking Island obelisk
        //    must stop outside the obstacle rather than entering it.
        let (idx_flat_ti, bytes_flat_ti) =
            geodata::NativeGeodata::test_region_with_wall_block(-3730, -3730, -90_000, 230_000);
        state
            .geodata
            .register_test_region(17, 25, idx_flat_ti, bytes_flat_ti)
            .unwrap();
        assert!(
            state.geodata.is_in_virtual_obstacle(-84_260, 242_980)
                && !state.geodata.is_in_virtual_obstacle(-84_260, 242_980 - 5_000),
            "positive/negative control on obelisk geometry"
        );
        let _ = state
            .hot_world
            .set_position(char_id as u32, -84_260.0, 242_980.0 + 9_900.0, -3_730.0);
        let mut out_probe_obs = Vec::new();
        let accepted_probe_obs = start_player_move_to(
            &mut state,
            conn_id,
            -84_260,
            242_980 - 5_000,
            -3_730,
            &[],
            &mut out_probe_obs,
        );
        let dest_probe_obs = out_probe_obs.iter().find_map(|cmd| {
            let OutboundCmd::Send(_, frame) = cmd else { return None };
            let body = l2_c4_protocol::unframe_body(frame).ok()?;
            (body.first() == Some(&0x01) && body.len() >= 17).then(|| {
                (
                    i32::from_le_bytes([body[5], body[6], body[7], body[8]]),
                    i32::from_le_bytes([body[9], body[10], body[11], body[12]]),
                )
            })
        });
        assert!(
            accepted_probe_obs,
            "long move toward obelisk clamps cleanly outside virtual obstacle"
        );
        assert!(
            dest_probe_obs.is_some_and(|(x, y)| {
                y > 243_187
                    && y < 242_980 + 9_900
                    && !state.geodata.is_in_virtual_obstacle(x, y)
            }),
            "long move must clamp outside obelisk boundary, got {dest_probe_obs:?}"
        );
    }

    #[test]
    fn start_player_move_to_swimming_enforces_climb_wall_surface_and_door_barriers() {
        let data_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let world_data =
            Arc::new(LoadedWorldData::load_from_dir(&data_dir).expect("load real data dir"));
        let temp = super::super::tests::TempDirGuard::new("move_swim_guard");
        let (mut store, _) = WorldStore::open(&temp.path.join("world.sqlite")).unwrap();
        store.set_world_data(Arc::clone(&world_data));
        store.ensure_account("headless_sw1", "test").unwrap();
        let ch = store
            .create_character(NewCharacterSpec {
                username: "headless_sw1".to_string(),
                name: "HeadlessSwim1".to_string(),
                class_id: 0,
                race: 0,
                sex: 0,
                face: 0,
                hair: 0,
                hair_color: 0,
                level: 20,
                hp: 80.0,
                max_hp: 80.0,
                mp: 30.0,
                max_mp: 30.0,
                cp: 32.0,
                max_cp: 32.0,
                loc_x: 64,
                loc_y: 40,
                loc_z: -200,
                starter_items: vec![],
                starter_skills: vec![],
                starter_shortcuts: vec![],
            })
            .unwrap();
        let char_id = ch.id;
        let (_, view) = build_user_info_and_view(&ch, &world_data, 0);

        let wall_clock = WallClock::new();
        let start_ms = wall_clock.now_ms();
        let mut state = WorldState {
            sim: WorldSim::default(),
            sessions: HashMap::new(),
            char_to_conn: HashMap::new(),
            hot_world: HotWorldEngine::new(DEFAULT_SPATIAL_CELL_SIZE).unwrap(),
            aoi_grid: SpatialGrid2D::new(DEFAULT_SPATIAL_CELL_SIZE).unwrap(),
            npc_world: NpcWorld::new(start_ms),
            ground_items: GroundItemWorld::new(),
            geodata: geodata::NativeGeodata::new(std::path::PathBuf::new()),
            arena_duel: None,
            clock: MultiRateClock::new(start_ms),
            wall_clock,
            tick_count: 0,
            last_committed_pos: HashMap::new(),
            last_checkpoint_ms: start_ms,
            closing: false,
            scratch_combat_conns: Vec::new(),
            aoi_online_scratch: Vec::new(),
            aoi_scratch_ids: Vec::new(),
            aoi_desired_actors: HashSet::new(),
            aoi_desired_npcs: HashSet::new(),
            aoi_desired_ground_items: HashSet::new(),
            aoi_arrived_actors: Vec::new(),
            aoi_departed_actors: Vec::new(),
            aoi_arrived_npcs: Vec::new(),
            aoi_departed_npcs: Vec::new(),
            aoi_arrived_ground_items: Vec::new(),
            aoi_departed_ground_items: Vec::new(),
        };
        let conn_id = 78u64;
        let mut sess = ConnSession::new([0u8; 8]);
        sess.phase = ConnPhase::InWorld;
        sess.username = Some("headless_sw1".to_string());
        sess.selected_char_id = Some(char_id);
        sess.actor = Some(view);
        state.sessions.insert(conn_id, sess);
        state.char_to_conn.insert(char_id, conn_id);
        let _ = state.hot_world.upsert_entity(EntitySpec {
            entity_id: char_id as u32,
            flags: FLAG_ALIVE | FLAG_REAL_PLAYER,
            hp: 80.0,
            max_hp: 80.0,
            mp: 30.0,
            max_mp: 30.0,
            cp: 32.0,
            max_cp: 32.0,
            hp_regen: 2.0,
            mp_regen: 1.0,
            cp_regen: 1.0,
            x: 64.0,
            y: 40.0,
            z: -200.0,
            move_speed: 120.0,
            aggro_radius: 0.0,
            aggro_eligible_at_ms: 0,
            lod_tier: 0,
        });

        // Region (20, 18) layout (block index = (bx << 8) + by):
        // - default blocks: flat z = -200
        // - block (1, 0) [x=128..255, y=0..127]: flat z = -168 (+32u climb)
        // - block (1, 1) [x=128..255, y=128..255]: flat z = -167 (+33u climb)
        // - block (1, 2) [x=128..255, y=256..383]: complex closed wall (nswe = 0, z = -200)
        // - block (0, 3) [x=0..127, y=384..511]: flat z = -120
        // - block (1, 3) [x=128..255, y=384..511]: flat z = -50 (above surface -100)
        // - block (0, 4) [x=0..127, y=512..639]: flat z = -400 (deep seabed)
        // - block (1, 4) [x=128..255, y=512..639]: flat z = -360 (+40u shelf below mid-water -120)
        // - block (0, 5) [x=0..127, y=640..767]: flat z = -400 (deep seabed)
        // - block (1, 5) [x=128..255, y=640..767]: complex closed wall (nswe = 0, z = -400)
        let mut idx = vec![0i32; 256 * 256];
        let mut bytes = vec![0u8];
        bytes.extend_from_slice(&(-200i16).to_le_bytes());
        let off_32 = bytes.len() as i32;
        bytes.push(0u8);
        bytes.extend_from_slice(&(-168i16).to_le_bytes());
        let off_33 = bytes.len() as i32;
        bytes.push(0u8);
        bytes.extend_from_slice(&(-167i16).to_le_bytes());
        let off_closed = bytes.len() as i32;
        bytes.push(1u8);
        let raw_closed = (((-200i16) << 1) as u16) & 0xfff0;
        for _ in 0..64 {
            bytes.extend_from_slice(&raw_closed.to_le_bytes());
        }
        let off_120 = bytes.len() as i32;
        bytes.push(0u8);
        bytes.extend_from_slice(&(-120i16).to_le_bytes());
        let off_50 = bytes.len() as i32;
        bytes.push(0u8);
        bytes.extend_from_slice(&(-50i16).to_le_bytes());
        let off_400 = bytes.len() as i32;
        bytes.push(0u8);
        bytes.extend_from_slice(&(-400i16).to_le_bytes());
        let off_360 = bytes.len() as i32;
        bytes.push(0u8);
        bytes.extend_from_slice(&(-360i16).to_le_bytes());
        let off_closed_400 = bytes.len() as i32;
        bytes.push(1u8);
        let raw_closed_400 = (((-400i16) << 1) as u16) & 0xfff0;
        for _ in 0..64 {
            bytes.extend_from_slice(&raw_closed_400.to_le_bytes());
        }
        idx[1 << 8] = off_32;
        idx[(1 << 8) + 1] = off_33;
        idx[(1 << 8) + 2] = off_closed;
        idx[3] = off_120;
        idx[(1 << 8) + 3] = off_50;
        idx[4] = off_400;
        idx[(1 << 8) + 4] = off_360;
        idx[5] = off_400;
        idx[(1 << 8) + 5] = off_closed_400;
        state.geodata.register_test_region(20, 18, idx, bytes).unwrap();

        let water = [l2_world_data::zones::WaterZone {
            id: 77,
            shape: l2_world_data::zones::WaterZoneShape::Cuboid,
            min_x: 0,
            max_x: 1000,
            min_y: 0,
            max_y: 1000,
            min_z: -500,
            max_z: -100,
        }];
        let move_dest = |cmds: &[OutboundCmd]| -> Option<(i32, i32, i32)> {
            cmds.iter().find_map(|cmd| {
                let OutboundCmd::Send(_, frame) = cmd else { return None };
                let body = unframe_body(frame).ok()?;
                (body.first() == Some(&0x01) && body.len() >= 17).then(|| {
                    (
                        i32::from_le_bytes([body[5], body[6], body[7], body[8]]),
                        i32::from_le_bytes([body[9], body[10], body[11], body[12]]),
                        i32::from_le_bytes([body[13], body[14], body[15], body[16]]),
                    )
                })
            })
        };
        let has_action_failed = |cmds: &[OutboundCmd]| -> bool {
            cmds.iter().any(|cmd| {
                matches!(cmd, OutboundCmd::Send(_, frame)
                    if unframe_body(frame).ok().and_then(|b| b.first().copied()) == Some(0x25))
            })
        };

        // 1. Positive control: +32u seabed climb succeeds underwater.
        let mut out = Vec::new();
        assert!(start_player_move_to(&mut state, conn_id, 160, 40, -168, &water, &mut out));
        assert_eq!(move_dest(&out), Some((160, 40, -168)));

        // 2. Negative control: +33u seabed climb clamps before x=128.
        let _ = state.hot_world.set_position(char_id as u32, 64.0, 160.0, -200.0);
        out.clear();
        assert!(start_player_move_to(&mut state, conn_id, 160, 160, -167, &water, &mut out));
        assert!(
            move_dest(&out).is_some_and(|(x, _, z)| x > 64 && x < 128 && z <= -100),
            "+33u underwater climb must clamp before x=128, got {:?}",
            move_dest(&out)
        );

        // 3. Underwater closed wall block (nswe == 0) clamps before x=128.
        let _ = state.hot_world.set_position(char_id as u32, 64.0, 300.0, -200.0);
        out.clear();
        assert!(start_player_move_to(&mut state, conn_id, 300, 300, -200, &water, &mut out));
        assert!(
            move_dest(&out).is_some_and(|(x, _, z)| x > 64 && x < 128 && z <= -100),
            "underwater closed wall must clamp before x=128, got {:?}",
            move_dest(&out)
        );

        // 4. Water-surface clamping vs dry bank: block (1, 3) sits at -50 (+50u above
        //    water surface -100), so swimming from -120 clamps at the shoreline edge
        //    instead of clipping underwater into solid terrain above sea level.
        let _ = state.hot_world.set_position(char_id as u32, 64.0, 420.0, -120.0);
        out.clear();
        assert!(start_player_move_to(&mut state, conn_id, 160, 420, -100, &water, &mut out));
        assert_eq!(move_dest(&out), Some((127, 420, -100)));

        // 5. Mid-water swim depth preserved (not snapped down to seabed -200 or shifted by actor.size).
        let _ = state.hot_world.set_position(char_id as u32, 64.0, 40.0, -150.0);
        out.clear();
        assert!(start_player_move_to(&mut state, conn_id, 100, 40, -120, &water, &mut out));
        assert_eq!(move_dest(&out), Some((100, 40, -120)));

        // 6. Mid-water swim (-120 over seabed -400) clears a +40u underwater shelf (-360).
        let _ = state.hot_world.set_position(char_id as u32, 64.0, 560.0, -120.0);
        out.clear();
        assert!(start_player_move_to(&mut state, conn_id, 160, 560, -120, &water, &mut out));
        assert_eq!(move_dest(&out), Some((160, 560, -120)));

        // 7. Mid-water swim (-120 over seabed -400) hitting a closed wall clamps without plunging.
        let _ = state.hot_world.set_position(char_id as u32, 64.0, 680.0, -120.0);
        out.clear();
        assert!(start_player_move_to(&mut state, conn_id, 300, 680, -120, &water, &mut out));
        assert!(
            move_dest(&out).is_some_and(|(x, _, z)| x > 64 && x < 128 && z == -120),
            "mid-water wall clamp must preserve z=-120 instead of plunging to -400, got {:?}",
            move_dest(&out)
        );

        // 8. Closed dynamic door underwater blocks swim; opening door permits swim.
        state.geodata.hydrate_garden_of_eva_barriers(
            vec![[100.0, 780.0, -500.0, 102.0, 900.0, 0.0]],
            true,
        );
        let _ = state.hot_world.set_position(char_id as u32, 64.0, 840.0, -200.0);
        out.clear();
        assert!(!start_player_move_to(&mut state, conn_id, 200, 840, -200, &water, &mut out));
        assert!(has_action_failed(&out), "closed underwater door must emit ActionFailed");
        state.geodata.set_garden_closed(false);
        out.clear();
        assert!(start_player_move_to(&mut state, conn_id, 200, 840, -200, &water, &mut out));
        assert_eq!(move_dest(&out), Some((200, 840, -200)));

        // 9. Long-move (>9900u) swimming branch: open swim stays underwater at mid-water Z,
        //    wall clamp preserves mid-water Z without plunging, and water-to-land exit
        //    (probe_water_surface.is_none()) snaps cleanly onto the dry floor.
        let wide_water = [l2_world_data::zones::WaterZone {
            id: 78,
            shape: l2_world_data::zones::WaterZoneShape::Cuboid,
            min_x: 0,
            max_x: 15_000,
            min_y: 0,
            max_y: 1_000,
            min_z: -500,
            max_z: -100,
        }];
        let _ = state.hot_world.set_position(char_id as u32, 64.0, 40.0, -120.0);
        out.clear();
        assert!(start_player_move_to(&mut state, conn_id, 12_064, 40, -120, &wide_water, &mut out));
        assert_eq!(
            move_dest(&out),
            Some((9_964, 40, -120)),
            "long open swim must cap at 9900u probe and preserve mid-water z=-120"
        );

        let _ = state.hot_world.set_position(char_id as u32, 64.0, 680.0, -120.0);
        out.clear();
        assert!(start_player_move_to(&mut state, conn_id, 12_064, 680, -120, &wide_water, &mut out));
        assert!(
            move_dest(&out).is_some_and(|(x, _, z)| x > 64 && x < 128 && z == -120),
            "long swim hitting wall must clamp before x=128 without plunging to -400, got {:?}",
            move_dest(&out)
        );

        let shore_water = [l2_world_data::zones::WaterZone {
            id: 79,
            shape: l2_world_data::zones::WaterZoneShape::Cuboid,
            min_x: 0,
            max_x: 5_000,
            min_y: 0,
            max_y: 1_000,
            min_z: -500,
            max_z: -100,
        }];
        let _ = state.hot_world.set_position(char_id as u32, 64.0, 40.0, -120.0);
        out.clear();
        assert!(start_player_move_to(&mut state, conn_id, 12_064, 40, -120, &shore_water, &mut out));
        assert_eq!(
            move_dest(&out),
            Some((9_964, 40, -200)),
            "long water-to-land exit must trace dry walk and land on floor z=-200"
        );
    }

    #[test]
    fn environmental_zones_sync_and_tick_cover_all_four_types_and_guards() {
        let mut world_data = LoadedWorldData::minimal_builtin();
        let sq = |min_x, max_x, min_y, max_y| {
            vec![
                l2_world_data::zones::ZonePoint { x: min_x, y: min_y },
                l2_world_data::zones::ZonePoint { x: max_x, y: min_y },
                l2_world_data::zones::ZonePoint { x: max_x, y: max_y },
                l2_world_data::zones::ZonePoint { x: min_x, y: max_y },
            ]
        };
        world_data.env_zones = l2_world_data::zones::EnvironmentalZones {
            damage: vec![l2_world_data::zones::DamageZoneDef {
                id: 1,
                name: "test_dmg".to_string(),
                shape: l2_world_data::zones::PolygonZone::new(-100, 100, sq(0, 100, 0, 100)),
                dmg_hp_per_sec: 18.0,
                dmg_mp_per_sec: 0.0,
                initial_delay_ms: 10,
                reuse_ms: 5000,
                default_enabled: true,
            }],
            poison: vec![
                l2_world_data::zones::PoisonZoneDef {
                    id: 1,
                    name: "test_poison_on".to_string(),
                    shape: l2_world_data::zones::PolygonZone::new(-100, 100, sq(200, 300, 0, 100)),
                    skill_id: 4148,
                    skill_level: 4,
                    chance_pct: 100,
                    initial_delay_ms: 10,
                    reuse_ms: 5000,
                    default_enabled: true,
                    duration_ms: 6000,
                    tick_ms: 3000,
                    dmg_per_tick: 31.0,
                    p_atk_spd_mul: None,
                    abnormal: Some("poison".to_string()),
                    extra_skills: Vec::new(),
                },
                l2_world_data::zones::PoisonZoneDef {
                    id: 2,
                    name: "test_poison_off".to_string(),
                    shape: l2_world_data::zones::PolygonZone::new(-100, 100, sq(200, 300, 0, 100)),
                    skill_id: 4148,
                    skill_level: 9,
                    chance_pct: 100,
                    initial_delay_ms: 10,
                    reuse_ms: 5000,
                    default_enabled: false,
                    duration_ms: 6000,
                    tick_ms: 3000,
                    dmg_per_tick: 49.0,
                    p_atk_spd_mul: None,
                    abnormal: Some("poison".to_string()),
                    extra_skills: Vec::new(),
                },
            ],
            swamp: vec![l2_world_data::zones::SwampZoneDef {
                id: 1,
                name: "test_swamp".to_string(),
                shape: l2_world_data::zones::PolygonZone::new(-100, 100, sq(400, 500, 0, 100)),
                move_bonus: 0.5,
                default_enabled: true,
            }],
            mother_tree: vec![l2_world_data::zones::MotherTreeZoneDef {
                id: 1,
                name: "test_mt".to_string(),
                shape: l2_world_data::zones::PolygonZone::new(-100, 100, sq(600, 700, 0, 100)),
                affected_race: Some(1),
                hp_regen_bonus: 2.0,
                mp_regen_bonus: 1.0,
                enter_msg_id: 114,
                leave_msg_id: 115,
            }],
        };

        let world_data = Arc::new(world_data);
        let temp = super::super::tests::TempDirGuard::new("env_zones");
        let (mut raw_store, _) = WorldStore::open(&temp.path.join("world.sqlite")).unwrap();
        raw_store.set_world_data(Arc::clone(&world_data));
        raw_store.ensure_account("headless_env", "test").unwrap();
        let ch = raw_store
            .create_character(NewCharacterSpec {
                username: "headless_env".to_string(),
                name: "HeadlessEnvE".to_string(),
                class_id: 18,
                race: 1,
                sex: 0,
                face: 0,
                hair: 0,
                hair_color: 0,
                level: 10,
                hp: 100.0,
                max_hp: 100.0,
                mp: 50.0,
                max_mp: 50.0,
                cp: 40.0,
                max_cp: 40.0,
                loc_x: 50,
                loc_y: 50,
                loc_z: 0,
                starter_items: vec![],
                starter_skills: vec![],
                starter_shortcuts: vec![],
            })
            .unwrap();
        let elf_id = ch.id;
        let (_, mut view) = build_user_info_and_view(&ch, &world_data, 0);
        let store = Arc::new(Mutex::new(raw_store));

        let wall_clock = WallClock::new();
        let start_ms = wall_clock.now_ms();
        let mut state = WorldState {
            sim: WorldSim::default(),
            sessions: HashMap::new(),
            char_to_conn: HashMap::new(),
            hot_world: HotWorldEngine::new(DEFAULT_SPATIAL_CELL_SIZE).unwrap(),
            aoi_grid: SpatialGrid2D::new(DEFAULT_SPATIAL_CELL_SIZE).unwrap(),
            npc_world: NpcWorld::new(start_ms),
            ground_items: GroundItemWorld::new(),
            geodata: geodata::NativeGeodata::new(std::path::PathBuf::new()),
            arena_duel: None,
            clock: MultiRateClock::new(start_ms),
            wall_clock,
            tick_count: 0,
            last_committed_pos: HashMap::new(),
            last_checkpoint_ms: start_ms,
            closing: false,
            scratch_combat_conns: Vec::new(),
            aoi_online_scratch: Vec::new(),
            aoi_scratch_ids: Vec::new(),
            aoi_desired_actors: HashSet::new(),
            aoi_desired_npcs: HashSet::new(),
            aoi_desired_ground_items: HashSet::new(),
            aoi_arrived_actors: Vec::new(),
            aoi_departed_actors: Vec::new(),
            aoi_arrived_npcs: Vec::new(),
            aoi_departed_npcs: Vec::new(),
            aoi_arrived_ground_items: Vec::new(),
            aoi_departed_ground_items: Vec::new(),
        };
        let mut sess = ConnSession::new([0u8; 8]);
        sess.phase = ConnPhase::InWorld;
        sess.username = Some("headless_env".to_string());
        sess.selected_char_id = Some(elf_id);
        sess.actor = Some(view.clone());
        state.sessions.insert(1, sess);
        state.char_to_conn.insert(elf_id, 1);
        let _ = state.hot_world.upsert_entity(EntitySpec {
            entity_id: elf_id as u32,
            flags: FLAG_ALIVE | FLAG_REAL_PLAYER,
            hp: 100.0,
            max_hp: 100.0,
            mp: 50.0,
            max_mp: 50.0,
            cp: 40.0,
            max_cp: 40.0,
            hp_regen: 2.0,
            mp_regen: 1.0,
            cp_regen: 1.0,
            x: 50.0,
            y: 50.0,
            z: 0.0,
            move_speed: 120.0,
            aggro_radius: 0.0,
            aggro_eligible_at_ms: 0,
            lod_tier: 0,
        });

        let mut out = Vec::new();
        // 1. Damage zone bypasses CP and reduces HP.
        sync_environmental_zones(&world_data, &store, &mut state, 1, 50, 50, 0, start_ms, &mut out);
        tick_environmental_zones(&world_data, &store, &mut state, start_ms + 15, &mut out);
        let snap_after_dmg = state.hot_world.get_entity(elf_id as u32).unwrap();
        assert!((snap_after_dmg.hp - 82.0).abs() < 1e-3, "expected 100->82 HP, got {}", snap_after_dmg.hp);
        assert!((snap_after_dmg.cp - 40.0).abs() < 1e-3, "damage zone must bypass CP");

        // 2. Poison zone applies enabled 4148-4 (with poison abnormal & DoT) and ignores disabled 4148-9.
        let _ = state.hot_world.set_position(elf_id as u32, 250.0, 50.0, 0.0);
        sync_environmental_zones(&world_data, &store, &mut state, 1, 250, 50, 0, start_ms + 20, &mut out);
        tick_environmental_zones(&world_data, &store, &mut state, start_ms + 40, &mut out);
        let effs = &state.sessions[&1].effects;
        assert_eq!(effs.len(), 1, "disabled poison zone must not apply");
        assert_eq!(effs[0].id, 4148);
        assert_eq!(effs[0].level, 4);
        assert_eq!(effs[0].key, "poison");
        assert_eq!(effs[0].dot.as_ref().map(|d| (d.amount, d.remaining)), Some((31.0, 2)));
        assert!(effs[0].sequence >= 1, "apply_to_store must pre-increment effect sequence from 0");
        let first_seq = effs[0].sequence;

        // 2b. Re-apply at reuseMs (before 6000ms expiry) refreshes expiry & advances sequence.
        let t_refresh = start_ms + 5040;
        tick_environmental_zones(&world_data, &store, &mut state, t_refresh, &mut out);
        let effs_r = &state.sessions[&1].effects;
        assert_eq!(effs_r.len(), 1);
        assert_eq!(effs_r[0].expires_at_ms, Some(t_refresh + 6000));
        assert!(effs_r[0].sequence > first_seq, "refresh must allocate strictly higher sequence");

        // 2c. Weaker existing poison (lv 2) is displaced by zone 4148-4 (no duplicate poison DoT);
        //     stronger existing poison (lv 9) blocks zone 4148-4.
        let make_poison = |id, lvl, seq| super::effects::ActiveEffect {
            key: "poison".to_string(),
            id,
            level: lvl,
            name: "Poison".to_string(),
            kind: l2_hot_combat_core::EffectKind::Debuff,
            category: "poison".to_string(),
            stack_family: None,
            stack_order: f64::from(lvl),
            dispellable: true,
            toggle: false,
            stats: Vec::new(),
            conditional_stats: Vec::new(),
            bool_stats: Vec::new(),
            dot: Some(super::effects::PeriodicTick {
                interval_ms: 3000,
                remaining: 3,
                amount: 10.0,
                next_at_ms: t_refresh + 8000,
            }),
            hot: None,
            mana_dot: None,
            mana_hot: None,
            source_id: 0,
            source_playable: false,
            expires_at_ms: Some(t_refresh + 20_000),
            sequence: seq,
        };
        if let Some(s) = state.sessions.get_mut(&1) {
            s.effects = vec![make_poison(1168, 2, 100)];
            s.env_poison_next_ms.insert(1, t_refresh + 5000);
        }
        tick_environmental_zones(&world_data, &store, &mut state, t_refresh + 5000, &mut out);
        assert_eq!(state.sessions[&1].effects.len(), 1);
        assert_eq!(state.sessions[&1].effects[0].id, 4148, "weaker poison must be displaced");
        assert_eq!(state.sessions[&1].effects[0].level, 4);
        if let Some(s) = state.sessions.get_mut(&1) {
            s.effects = vec![make_poison(4148, 9, 105)];
            s.env_poison_next_ms.insert(1, t_refresh + 10_000);
        }
        tick_environmental_zones(&world_data, &store, &mut state, t_refresh + 10_000, &mut out);
        assert_eq!(state.sessions[&1].effects.len(), 1);
        assert_eq!(state.sessions[&1].effects[0].level, 9, "stronger poison must block weaker zone poison");

        // 2d. Unified 20-slot pool: 20 buffs + zone poison debuff evicts oldest buff (total == 20).
        let mut twenty_buffs: Vec<super::effects::ActiveEffect> = (1u32..=20)
            .map(|i| super::effects::ActiveEffect {
                key: format!("buff_{i}"),
                id: 5000 + i,
                level: 1,
                name: format!("Buff{i}"),
                kind: l2_hot_combat_core::EffectKind::Buff,
                category: format!("buff_{i}"),
                stack_family: None,
                stack_order: 1.0,
                dispellable: true,
                toggle: false,
                stats: Vec::new(),
                conditional_stats: Vec::new(),
                bool_stats: Vec::new(),
                dot: None,
                hot: None,
                mana_dot: None,
                mana_hot: None,
                source_id: 0,
                source_playable: false,
                expires_at_ms: Some(t_refresh + 60_000),
                sequence: 200 + u64::from(i),
            })
            .collect();
        state.npc_world.next_effect_seq = 220;
        if let Some(s) = state.sessions.get_mut(&1) {
            s.effects = std::mem::take(&mut twenty_buffs);
            s.env_poison_next_ms.insert(1, t_refresh + 15_000);
        }
        tick_environmental_zones(&world_data, &store, &mut state, t_refresh + 15_000, &mut out);
        let pool = &state.sessions[&1].effects;
        assert_eq!(pool.len(), 20, "C4 20-slot pool must evict oldest buff on poison zone debuff");
        assert!(!pool.iter().any(|e| e.id == 5001), "oldest buff (seq 201) must be evicted");
        assert!(pool.iter().any(|e| e.id == 4148 && e.sequence == 221), "poison debuff must receive seq 221");

        // 2e. In-place revival (revive_connected_player) re-syncs environmental zones immediately.
        let prev_flags = state.hot_world.get_entity(elf_id as u32).unwrap().flags;
        let _ = state.hot_world.set_flags(elf_id as u32, prev_flags & !FLAG_ALIVE);
        let _ = state.hot_world.set_position(elf_id as u32, 50.0, 50.0, 0.0);
        if let Some(s) = state.sessions.get_mut(&1) {
            s.env_damage_next_ms.clear();
            s.env_poison_next_ms.clear();
            s.env_swamp_move_mul = 1.0;
            s.env_mother_tree = None;
        }
        super::skills::revive_connected_player_for_test(&world_data, &store, &mut state, elf_id as u32, 0.0, &mut out);
        assert!(
            state.sessions[&1].env_damage_next_ms.contains_key(&1),
            "revive inside damage zone must re-arm env_damage_next_ms"
        );
        // Reset cleanly before swamp/MT/lethal checks.
        let _ = state.hot_world.set_vitals(elf_id as u32, 100.0, 100.0, 50.0, 50.0, 40.0, 40.0);
        if let Some(s) = state.sessions.get_mut(&1) {
            s.effects.clear();
            s.env_damage_next_ms.clear();
            s.env_poison_next_ms.clear();
        }

        // 3. Swamp zone halves speed multiplier and restores on exit.
        let _ = state.hot_world.set_position(elf_id as u32, 450.0, 50.0, 0.0);
        sync_environmental_zones(&world_data, &store, &mut state, 1, 450, 50, 0, start_ms + 50, &mut out);
        assert_eq!(state.sessions[&1].env_swamp_move_mul, 0.5);
        let _ = state.hot_world.set_position(elf_id as u32, 900.0, 50.0, 0.0);
        sync_environmental_zones(&world_data, &store, &mut state, 1, 900, 50, 0, start_ms + 60, &mut out);
        assert_eq!(state.sessions[&1].env_swamp_move_mul, 1.0);

        // 4. Mother Tree applies to Elf (race 1) with enter 114 / exit 115 AND boosts hp_regen/mp_regen, not Human (race 0).
        let _ = state.hot_world.set_position(elf_id as u32, 900.0, 50.0, 0.0);
        super::effects::refresh_player_after_effect_change(&world_data, &store, &mut state, 1, start_ms + 65, true, &mut out);
        let regen_out = state.sessions[&1].actor.as_ref().map(|a| (a.hp_regen_per_s, a.mp_regen_per_s)).unwrap();
        let _ = state.hot_world.set_position(elf_id as u32, 650.0, 50.0, 0.0);
        let mut elf_mt_out = Vec::new();
        sync_environmental_zones(&world_data, &store, &mut state, 1, 650, 50, 0, start_ms + 70, &mut elf_mt_out);
        assert_eq!(state.sessions[&1].env_mother_tree, Some((1, 2.0, 1.0, 115)));
        let regen_in = state.sessions[&1].actor.as_ref().map(|a| (a.hp_regen_per_s, a.mp_regen_per_s)).unwrap();
        assert!((regen_in.0 - regen_out.0 - 2.0 / 3.0).abs() < 1e-4, "expected hp_regen +{:.4}, got {regen_out:?} -> {regen_in:?}", 2.0 / 3.0);
        assert!((regen_in.1 - regen_out.1 - 1.0 / 3.0).abs() < 1e-4, "expected mp_regen +{:.4}, got {regen_out:?} -> {regen_in:?}", 1.0 / 3.0);
        let _ = state.hot_world.set_vitals(elf_id as u32, 50.0, 100.0, 20.0, 50.0, 40.0, 40.0);
        let _ = state.hot_world.step_vitals(3.0, false);
        let after_in = state.hot_world.get_entity(elf_id as u32).unwrap();
        let gain_in = (f64::from(after_in.hp) - 50.0, f64::from(after_in.mp) - 20.0);
        assert!((gain_in.0 - regen_in.0 * 3.0 * 1.1).abs() < 0.05, "hot_world HP regen mismatch: got {gain_in:?}, expected {}", regen_in.0 * 3.0 * 1.1);
        assert!((gain_in.1 - regen_in.1 * 3.0 * 1.1).abs() < 0.05, "hot_world MP regen mismatch: got {gain_in:?}, expected {}", regen_in.1 * 3.0 * 1.1);
        let _ = state.hot_world.set_vitals(elf_id as u32, 100.0, 100.0, 50.0, 50.0, 40.0, 40.0);
        assert!(elf_mt_out.iter().any(|c| matches!(c, OutboundCmd::Send(1, f) if unframe_body(f).ok().is_some_and(|b| b.len() >= 5 && b[0] == 0x64 && i32::from_le_bytes([b[1], b[2], b[3], b[4]]) == 114))));
        let mut elf_exit_out = Vec::new();
        sync_environmental_zones(&world_data, &store, &mut state, 1, 900, 50, 0, start_ms + 80, &mut elf_exit_out);
        assert!(state.sessions[&1].env_mother_tree.is_none());
        let regen_after = state.sessions[&1].actor.as_ref().map(|a| (a.hp_regen_per_s, a.mp_regen_per_s)).unwrap();
        assert!((regen_after.0 - regen_out.0).abs() < 1e-4, "hp_regen must restore on exit");
        assert!((regen_after.1 - regen_out.1).abs() < 1e-4, "mp_regen must restore on exit");
        assert!(elf_exit_out.iter().any(|c| matches!(c, OutboundCmd::Send(1, f) if unframe_body(f).ok().is_some_and(|b| b.len() >= 5 && b[0] == 0x64 && i32::from_le_bytes([b[1], b[2], b[3], b[4]]) == 115))));
        view.race = 0;
        state.sessions.get_mut(&1).unwrap().actor = Some(view);
        sync_environmental_zones(&world_data, &store, &mut state, 1, 650, 50, 0, start_ms + 90, &mut out);
        assert!(state.sessions[&1].env_mother_tree.is_none());

        // 5. Lethal damage zone tick kills player and clears env timers/state.
        let _ = state.hot_world.set_vitals(elf_id as u32, 10.0, 100.0, 50.0, 50.0, 40.0, 40.0);
        let _ = state.hot_world.set_position(elf_id as u32, 50.0, 50.0, 0.0);
        sync_environmental_zones(&world_data, &store, &mut state, 1, 50, 50, 0, start_ms + 100, &mut out);
        let mut die_out = Vec::new();
        tick_environmental_zones(&world_data, &store, &mut state, start_ms + 120, &mut die_out);
        let dead_snap = state.hot_world.get_entity(elf_id as u32).unwrap();
        assert_eq!(dead_snap.flags & FLAG_ALIVE, 0);
        assert!(state.sessions[&1].env_damage_next_ms.is_empty());
        assert!(state.sessions[&1].env_poison_next_ms.is_empty());
        assert!(die_out.iter().any(|c| matches!(c, OutboundCmd::Send(1, f) if unframe_body(f).ok().is_some_and(|b| b.first() == Some(&0x06)))));

        // 6. Skill 4070 resolves via skill_rules to stack_family=pAtkSpdDown and category=debuff,
        //    so it never double-stacks with Wind Shackle (1206).
        let mut wd2 = LoadedWorldData::minimal_builtin();
        wd2.env_zones.poison.push(l2_world_data::zones::PoisonZoneDef {
            id: 99,
            name: "test_spore_4070".to_string(),
            shape: l2_world_data::zones::PolygonZone::new(-100, 100, sq(800, 900, 0, 100)),
            skill_id: 4070,
            skill_level: 1,
            chance_pct: 100,
            initial_delay_ms: 10,
            reuse_ms: 6000,
            default_enabled: true,
            duration_ms: 120_000,
            tick_ms: 0,
            dmg_per_tick: 0.0,
            p_atk_spd_mul: Some(0.77),
            abnormal: None,
            extra_skills: Vec::new(),
        });
        let wd2 = Arc::new(wd2);
        let prev_flags = state.hot_world.get_entity(elf_id as u32).unwrap().flags;
        let _ = state.hot_world.set_flags(elf_id as u32, prev_flags | FLAG_ALIVE);
        let _ = state.hot_world.set_vitals(elf_id as u32, 100.0, 100.0, 50.0, 50.0, 40.0, 40.0);
        let _ = state.hot_world.set_position(elf_id as u32, 850.0, 50.0, 0.0);
        let ws_existing = super::effects::ActiveEffect {
            key: "decrease_atk_spd".to_string(),
            id: 1206,
            level: 1,
            name: "Wind Shackle".to_string(),
            kind: l2_hot_combat_core::EffectKind::Debuff,
            category: "debuff".to_string(),
            stack_family: Some("pAtkSpdDown".to_string()),
            stack_order: 1.0,
            dispellable: true,
            toggle: false,
            stats: vec![("pAtkSpdMul".to_string(), 0.83)],
            conditional_stats: Vec::new(),
            bool_stats: Vec::new(),
            dot: None,
            hot: None,
            mana_dot: None,
            mana_hot: None,
            source_id: 0,
            source_playable: false,
            expires_at_ms: Some(start_ms + 200_000),
            sequence: 500,
        };
        if let Some(s) = state.sessions.get_mut(&1) {
            s.effects = vec![ws_existing];
            s.env_poison_next_ms.clear();
            s.env_damage_next_ms.clear();
        }
        sync_environmental_zones(&wd2, &store, &mut state, 1, 850, 50, 0, start_ms + 200, &mut out);
        tick_environmental_zones(&wd2, &store, &mut state, start_ms + 220, &mut out);
        let effs_4070 = &state.sessions[&1].effects;
        assert_eq!(effs_4070.len(), 1, "4070 must not stack alongside Wind Shackle 1206 (pAtkSpdDown)");
        assert_eq!(effs_4070[0].id, 4070);
        assert_eq!(effs_4070[0].stack_family.as_deref(), Some("pAtkSpdDown"));
        assert_eq!(effs_4070[0].category, "debuff");
        assert_eq!(effs_4070[0].key, "decrease_atk_spd");

        // 7. Dying inside Mother Tree with zero dispellable effects still marks pending_death_effect_recompute.
        let mut wd_mt = LoadedWorldData::minimal_builtin();
        wd_mt.env_zones.damage.push(l2_world_data::zones::DamageZoneDef {
            id: 77,
            name: "test_lethal".to_string(),
            shape: l2_world_data::zones::PolygonZone::new(-100, 100, sq(0, 100, 0, 100)),
            dmg_hp_per_sec: 500.0,
            dmg_mp_per_sec: 0.0,
            initial_delay_ms: 0,
            reuse_ms: 1000,
            default_enabled: true,
        });
        let wd_mt = Arc::new(wd_mt);
        let _ = state.hot_world.set_position(elf_id as u32, 50.0, 50.0, 0.0);
        let _ = state.hot_world.set_vitals(elf_id as u32, 10.0, 100.0, 50.0, 50.0, 40.0, 40.0);
        if let Some(s) = state.sessions.get_mut(&1) {
            s.effects.clear();
            s.pending_death_effect_recompute = false;
            s.env_mother_tree = Some((1, 2.0, 1.0, 115));
            s.env_damage_next_ms.insert(77, start_ms + 300);
        }
        tick_environmental_zones(&wd_mt, &store, &mut state, start_ms + 300, &mut out);
        assert!(state.sessions[&1].env_mother_tree.is_none());
        assert!(
            state.sessions[&1].pending_death_effect_recompute,
            "lethal env damage inside Mother Tree with no effects must set pending_death_effect_recompute"
        );

        // 8. Hot Springs spa_11 (4559:1) applies as EffectKind::Buff with non-Poison name.
        let mut wd_spa = LoadedWorldData::minimal_builtin();
        wd_spa.env_zones.poison.push(l2_world_data::zones::PoisonZoneDef {
            id: 101,
            name: "spa_11".to_string(),
            shape: l2_world_data::zones::PolygonZone::new(-100, 100, sq(1000, 1100, 0, 100)),
            skill_id: 4559,
            skill_level: 1,
            chance_pct: 100,
            initial_delay_ms: 0,
            reuse_ms: 9000,
            default_enabled: true,
            duration_ms: 600_000,
            tick_ms: 0,
            dmg_per_tick: 0.0,
            p_atk_spd_mul: None,
            abnormal: Some("big_head".to_string()),
            extra_skills: Vec::new(),
        });
        let wd_spa = Arc::new(wd_spa);
        let prev_flags = state.hot_world.get_entity(elf_id as u32).unwrap().flags;
        let _ = state.hot_world.set_flags(elf_id as u32, prev_flags | FLAG_ALIVE);
        let _ = state.hot_world.set_vitals(elf_id as u32, 100.0, 100.0, 50.0, 50.0, 40.0, 40.0);
        let _ = state.hot_world.set_position(elf_id as u32, 1050.0, 50.0, 0.0);
        if let Some(s) = state.sessions.get_mut(&1) {
            s.effects.clear();
            s.env_poison_next_ms.clear();
            s.env_damage_next_ms.clear();
        }
        sync_environmental_zones(&wd_spa, &store, &mut state, 1, 1050, 50, 0, start_ms + 400, &mut out);
        tick_environmental_zones(&wd_spa, &store, &mut state, start_ms + 410, &mut out);
        let spa_effs = &state.sessions[&1].effects;
        assert_eq!(spa_effs.len(), 1);
        assert_eq!(spa_effs[0].id, 4559);
        assert_eq!(spa_effs[0].kind, l2_hot_combat_core::EffectKind::Buff);
        assert_ne!(spa_effs[0].name, "Poison");
        assert_eq!(spa_effs[0].name, "Big Head");
        assert_eq!(spa_effs[0].key, "big_head");

        // 9. Serial poison zone (godad_swamp_pc1) applies both 4148:7 poison and 4146:3 pd_down.
        let mut wd_sw = LoadedWorldData::minimal_builtin();
        wd_sw.env_zones.poison.push(l2_world_data::zones::PoisonZoneDef {
            id: 102,
            name: "godad_swamp_pc1".to_string(),
            shape: l2_world_data::zones::PolygonZone::new(-100, 100, sq(1200, 1300, 0, 100)),
            skill_id: 4148,
            skill_level: 7,
            chance_pct: 100,
            initial_delay_ms: 0,
            reuse_ms: 9000,
            default_enabled: true,
            duration_ms: 5000,
            tick_ms: 5000,
            dmg_per_tick: 48.0,
            p_atk_spd_mul: None,
            abnormal: Some("poison".to_string()),
            extra_skills: vec![l2_world_data::zones::PoisonZoneExtraSkill {
                skill_id: 4146,
                skill_level: 3,
                duration_ms: 5000,
                tick_ms: 0,
                dmg_per_tick: 0.0,
                p_atk_spd_mul: None,
                p_def_mul: Some(0.77),
                abnormal: Some("pd_down".to_string()),
            }],
        });
        let wd_sw = Arc::new(wd_sw);
        let _ = state.hot_world.set_position(elf_id as u32, 1250.0, 50.0, 0.0);
        if let Some(s) = state.sessions.get_mut(&1) {
            s.effects.clear();
            s.env_poison_next_ms.clear();
            s.env_damage_next_ms.clear();
        }
        sync_environmental_zones(&wd_sw, &store, &mut state, 1, 1250, 50, 0, start_ms + 500, &mut out);
        tick_environmental_zones(&wd_sw, &store, &mut state, start_ms + 510, &mut out);
        let sw_effs = &state.sessions[&1].effects;
        assert_eq!(sw_effs.len(), 2, "serial poison zone must apply both 4148:7 and 4146:3");
        let e_poison = sw_effs.iter().find(|e| e.id == 4148).expect("4148:7 poison");
        assert_eq!(e_poison.kind, l2_hot_combat_core::EffectKind::Debuff);
        assert_eq!(e_poison.level, 7);
        assert_eq!(e_poison.key, "poison");
        assert_eq!(e_poison.dot.as_ref().map(|d| (d.amount, d.remaining)), Some((48.0, 1)));
        let e_pd = sw_effs.iter().find(|e| e.id == 4146).expect("4146:3 pd_down");
        assert_eq!(e_pd.kind, l2_hot_combat_core::EffectKind::Debuff);
        assert_eq!(e_pd.level, 3);
        assert_eq!(e_pd.key, "pd_down");
        assert_eq!(e_pd.stats, vec![("pDefMul".to_string(), 0.77)]);
        assert_eq!(e_pd.name, "Decrease P. Def.");

        // 10. Instant-skill dispel zone (spa_12): dispels matching Hot Springs diseases (4552/4554),
        // preserves unrelated buffs/diseases (4559, 4551), and respects disabled/0%-chance guards.
        let mk_eff = |id: u32, key: &str, kind: l2_hot_combat_core::EffectKind, seq: u64| {
            super::effects::ActiveEffect {
                key: key.to_string(),
                id,
                level: 1,
                name: key.to_string(),
                kind,
                category: key.to_string(),
                stack_family: None,
                stack_order: 1.0,
                dispellable: true,
                toggle: false,
                stats: Vec::new(),
                conditional_stats: Vec::new(),
                bool_stats: Vec::new(),
                dot: None,
                hot: None,
                mana_dot: None,
                mana_hot: None,
                source_id: 0,
                source_playable: false,
                expires_at_ms: Some(start_ms + 60_000),
                sequence: seq,
            }
        };
        let mut wd_inst = LoadedWorldData::minimal_builtin();
        wd_inst.special_zones.instant_skill.push(l2_world_data::zones::InstantSkillZoneDef {
            id: 1,
            name: "spa_12_test".to_string(),
            shape: l2_world_data::zones::PolygonZone::new(-100, 100, sq(1400, 1500, 0, 100)),
            skill_id: 4557,
            skill_prob: 100,
            unit_tick_ms: 9_000,
            initial_delay_ms: 1_000,
            default_enabled: true,
            dispel_skill_ids: vec![4552, 4554],
        });
        wd_inst.special_zones.instant_skill.push(l2_world_data::zones::InstantSkillZoneDef {
            id: 2,
            name: "spa_disabled_test".to_string(),
            shape: l2_world_data::zones::PolygonZone::new(-100, 100, sq(1600, 1700, 0, 100)),
            skill_id: 4556,
            skill_prob: 100,
            unit_tick_ms: 9_000,
            initial_delay_ms: 1_000,
            default_enabled: false,
            dispel_skill_ids: vec![4551, 4554],
        });
        wd_inst.special_zones.instant_skill.push(l2_world_data::zones::InstantSkillZoneDef {
            id: 3,
            name: "spa_zero_prob_test".to_string(),
            shape: l2_world_data::zones::PolygonZone::new(-100, 100, sq(1800, 1900, 0, 100)),
            skill_id: 4556,
            skill_prob: 0,
            unit_tick_ms: 9_000,
            initial_delay_ms: 1_000,
            default_enabled: true,
            dispel_skill_ids: vec![4551, 4554],
        });
        let wd_inst = Arc::new(wd_inst);
        let _ = state.hot_world.set_position(elf_id as u32, 1650.0, 50.0, 0.0);
        if let Some(s) = state.sessions.get_mut(&1) {
            s.effects = vec![
                mk_eff(4551, "spa_a", l2_hot_combat_core::EffectKind::Debuff, 1),
                mk_eff(4552, "spa_b", l2_hot_combat_core::EffectKind::Debuff, 2),
                mk_eff(4554, "spa_d", l2_hot_combat_core::EffectKind::Debuff, 3),
                mk_eff(4559, "big_head", l2_hot_combat_core::EffectKind::Buff, 4),
            ];
            s.env_instant_skill_next_ms.clear();
            s.env_poison_next_ms.clear();
            s.env_damage_next_ms.clear();
        }
        // Negative control: disabled zone never arms or dispels.
        sync_environmental_zones(&wd_inst, &store, &mut state, 1, 1650, 50, 0, start_ms + 600, &mut out);
        tick_environmental_zones(&wd_inst, &store, &mut state, start_ms + 2_000, &mut out);
        assert_eq!(state.sessions[&1].effects.len(), 4);
        assert!(state.sessions[&1].env_instant_skill_next_ms.is_empty());
        // Negative control: 0%-chance zone arms timer and re-arms unit_tick_ms, never dispels.
        let _ = state.hot_world.set_position(elf_id as u32, 1850.0, 50.0, 0.0);
        sync_environmental_zones(&wd_inst, &store, &mut state, 1, 1850, 50, 0, start_ms + 1_000, &mut out);
        tick_environmental_zones(&wd_inst, &store, &mut state, start_ms + 2_000, &mut out);
        assert_eq!(state.sessions[&1].effects.len(), 4, "0%-chance zone must never dispel");
        assert_eq!(state.sessions[&1].env_instant_skill_next_ms.get(&3), Some(&(start_ms + 11_000)));
        // Positive control: active spa_12 dispels 4552 and 4554 after initial_delay_ms, re-arms unit_tick_ms, keeps 4551 & 4559.
        let _ = state.hot_world.set_position(elf_id as u32, 1450.0, 50.0, 0.0);
        sync_environmental_zones(&wd_inst, &store, &mut state, 1, 1450, 50, 0, start_ms + 2_000, &mut out);
        tick_environmental_zones(&wd_inst, &store, &mut state, start_ms + 2_500, &mut out);
        assert_eq!(state.sessions[&1].effects.len(), 4, "must wait for initial_delay_ms=1000");
        tick_environmental_zones(&wd_inst, &store, &mut state, start_ms + 3_000, &mut out);
        let remaining_ids: Vec<u32> = state.sessions[&1].effects.iter().map(|e| e.id).collect();
        assert_eq!(remaining_ids, vec![4551, 4559]);
        assert_eq!(state.sessions[&1].env_instant_skill_next_ms.get(&1), Some(&(start_ms + 12_000)));
        // Zone exit clears pending instant-skill timer.
        let _ = state.hot_world.set_position(elf_id as u32, 3000.0, 50.0, 0.0);
        sync_environmental_zones(&wd_inst, &store, &mut state, 1, 3000, 50, 0, start_ms + 3_500, &mut out);
        assert!(state.sessions[&1].env_instant_skill_next_ms.is_empty());
    }

    #[test]
    fn env_damage_zone_applies_area_damage_and_block_getdamage() {
        let sq = |min_x, max_x, min_y, max_y| {
            vec![
                l2_world_data::zones::ZonePoint { x: min_x, y: min_y },
                l2_world_data::zones::ZonePoint { x: max_x, y: min_y },
                l2_world_data::zones::ZonePoint { x: max_x, y: max_y },
                l2_world_data::zones::ZonePoint { x: min_x, y: max_y },
            ]
        };
        let mut wd = LoadedWorldData::minimal_builtin();
        wd.env_zones.damage.push(l2_world_data::zones::DamageZoneDef {
            id: 77,
            name: "lava_test".to_string(),
            default_enabled: true,
            shape: l2_world_data::zones::PolygonZone::new(-200, 200, sq(0, 200, 0, 200)),
            dmg_hp_per_sec: 100.0,
            dmg_mp_per_sec: 20.0,
            initial_delay_ms: 0,
            reuse_ms: 1000,
        });
        let wd = Arc::new(wd);
        let temp = super::super::tests::TempDirGuard::new("env_area_block");
        let (mut raw_store, _) = WorldStore::open(&temp.path.join("world.sqlite")).unwrap();
        raw_store.set_world_data(Arc::clone(&wd));
        raw_store.ensure_account("headless_blk", "test").unwrap();
        let ch = raw_store
            .create_character(NewCharacterSpec {
                username: "headless_blk".to_string(),
                name: "HeadlessBlkA".to_string(),
                class_id: 18,
                race: 1,
                sex: 0,
                face: 0,
                hair: 0,
                hair_color: 0,
                level: 10,
                hp: 500.0,
                max_hp: 500.0,
                mp: 200.0,
                max_mp: 200.0,
                cp: 0.0,
                max_cp: 0.0,
                loc_x: 50,
                loc_y: 50,
                loc_z: 0,
                starter_items: vec![],
                starter_skills: vec![],
                starter_shortcuts: vec![],
            })
            .unwrap();
        let pid = ch.id as u32;
        let (_, view) = build_user_info_and_view(&ch, &wd, 0);
        let store = Arc::new(Mutex::new(raw_store));
        let mut hot_world =
            l2_hot_world_core::HotWorldEngine::new(DEFAULT_SPATIAL_CELL_SIZE).unwrap();
        let _ = hot_world.upsert_entity(l2_hot_world_core::EntitySpec {
            entity_id: pid,
            flags: FLAG_ALIVE,
            hp: 500.0,
            max_hp: 500.0,
            mp: 200.0,
            max_mp: 200.0,
            cp: 0.0,
            max_cp: 0.0,
            hp_regen: 0.0,
            mp_regen: 0.0,
            cp_regen: 0.0,
            x: 50.0,
            y: 50.0,
            z: 0.0,
            move_speed: 120.0,
            aggro_radius: 0.0,
            aggro_eligible_at_ms: 0,
            lod_tier: 0,
        });
        let wall_clock = WallClock::new();
        let mut state = WorldState {
            sim: WorldSim::default(),
            sessions: std::collections::HashMap::new(),
            char_to_conn: std::collections::HashMap::new(),
            hot_world,
            aoi_grid: SpatialGrid2D::new(DEFAULT_SPATIAL_CELL_SIZE).unwrap(),
            npc_world: super::super::npc_world::NpcWorld::new(1),
            ground_items: super::super::ground_items::GroundItemWorld::new(),
            geodata: super::super::geodata::NativeGeodata::new(std::path::PathBuf::new()),
            arena_duel: None,
            clock: MultiRateClock::new(1000),
            wall_clock,
            tick_count: 0,
            last_committed_pos: std::collections::HashMap::new(),
            last_checkpoint_ms: 1000,
            closing: false,
            scratch_combat_conns: Vec::new(),
            aoi_online_scratch: Vec::new(),
            aoi_scratch_ids: Vec::new(),
            aoi_desired_actors: std::collections::HashSet::new(),
            aoi_desired_npcs: std::collections::HashSet::new(),
            aoi_desired_ground_items: std::collections::HashSet::new(),
            aoi_arrived_actors: Vec::new(),
            aoi_departed_actors: Vec::new(),
            aoi_arrived_npcs: Vec::new(),
            aoi_departed_npcs: Vec::new(),
            aoi_arrived_ground_items: Vec::new(),
            aoi_departed_ground_items: Vec::new(),
        };
        let mut sess = ConnSession::new([0u8; 8]);
        sess.phase = ConnPhase::InWorld;
        sess.actor = Some(view);
        state.sessions.insert(1, sess);
        state.char_to_conn.insert(ch.id, 1);
        let mk_eff = |id: u32, key: &str, stats: Vec<(&str, f64)>, bool_stats: Vec<(&str, bool)>| {
            super::super::effects::ActiveEffect {
                key: key.to_string(),
                id,
                level: 1,
                name: key.to_string(),
                kind: l2_hot_combat_core::EffectKind::Buff,
                category: "buff".to_string(),
                stack_family: None,
                stack_order: 1.0,
                dispellable: true,
                toggle: false,
                stats: stats.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
                conditional_stats: Vec::new(),
                bool_stats: bool_stats.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
                dot: None,
                hot: None,
                mana_dot: None,
                mana_hot: None,
                source_id: 0,
                source_playable: false,
                expires_at_ms: Some(1_000_000),
                sequence: u64::from(id),
            }
        };
        let mut out = Vec::new();
        // 1. Positive control: Iron Body (areaDamageMul 0.6) + Dance of Protection (areaDamageDiff -30) -> 100*0.6 - 30 = 30 HP dmg.
        {
            let s = state.sessions.get_mut(&1).unwrap();
            s.effects = vec![
                mk_eff(295, "iron_body", vec![("areaDamageMul", 0.6)], vec![]),
                mk_eff(311, "dance_of_protection", vec![("areaDamageDiff", -30.0)], vec![]),
            ];
            s.env_damage_next_ms.insert(77, 1000);
        }
        tick_environmental_zones(&wd, &store, &mut state, 1000, &mut out);
        let s1 = state.hot_world.get_entity(pid).unwrap();
        assert_eq!(s1.hp, 470.0, "area damage must apply mul before diff (100 * 0.6 - 30 = 30)");
        assert_eq!(s1.mp, 180.0, "unblocked MP drain must apply");

        // 2. blockHp blocks zone HP damage while MP drain still applies.
        {
            let s = state.sessions.get_mut(&1).unwrap();
            s.effects = vec![mk_eff(9001, "block_hp", vec![], vec![("blockHp", true)])];
            s.env_damage_next_ms.insert(77, 2000);
        }
        tick_environmental_zones(&wd, &store, &mut state, 2000, &mut out);
        let s2 = state.hot_world.get_entity(pid).unwrap();
        assert_eq!(s2.hp, 470.0, "blockHp must block env zone HP damage");
        assert_eq!(s2.mp, 160.0, "blockHp must not block env zone MP drain");

        // 3. blockMp blocks zone MP drain while HP damage still applies.
        {
            let s = state.sessions.get_mut(&1).unwrap();
            s.effects = vec![mk_eff(9002, "block_mp", vec![], vec![("blockMp", true)])];
            s.env_damage_next_ms.insert(77, 3000);
        }
        tick_environmental_zones(&wd, &store, &mut state, 3000, &mut out);
        let s3 = state.hot_world.get_entity(pid).unwrap();
        assert_eq!(s3.hp, 370.0, "blockMp must not block env zone HP damage");
        assert_eq!(s3.mp, 160.0, "blockMp must block env zone MP drain");

        // 4. Drowning gated by blockHp.
        {
            let s = state.sessions.get_mut(&1).unwrap();
            s.in_water = true;
            s.liquid_status = l2_geodata_core::LiquidStatus::Submerged;
            s.next_drown_tick_ms = Some(4000);
            s.effects = vec![mk_eff(9001, "block_hp", vec![], vec![("blockHp", true)])];
        }
        tick_drowning(&wd, &store, &mut state, 4000, &mut out);
        assert_eq!(state.hot_world.get_entity(pid).unwrap().hp, 370.0, "blockHp must block drowning damage");
    }

    #[test]
    fn water_zone_shoreline_boundary_and_overlap_no_false_drown() {
        let wd = Arc::new(LoadedWorldData::minimal_builtin());
        let temp = super::super::tests::TempDirGuard::new("water_shoreline_exact");
        let (mut raw_store, _) = WorldStore::open(&temp.path.join("world.sqlite")).unwrap();
        raw_store.set_world_data(Arc::clone(&wd));
        raw_store.ensure_account("headless_wtr", "test").unwrap();
        let ch = raw_store
            .create_character(NewCharacterSpec {
                username: "headless_wtr".to_string(),
                name: "HeadlessWtrA".to_string(),
                class_id: 18,
                race: 1,
                sex: 0,
                face: 0,
                hair: 0,
                hair_color: 0,
                level: 10,
                hp: 500.0,
                max_hp: 500.0,
                mp: 200.0,
                max_mp: 200.0,
                cp: 0.0,
                max_cp: 0.0,
                loc_x: 0,
                loc_y: 0,
                loc_z: -200,
                starter_items: vec![],
                starter_skills: vec![],
                starter_shortcuts: vec![],
            })
            .unwrap();
        let pid = ch.id as u32;
        let (_, view) = build_user_info_and_view(&ch, &wd, 0);
        let mut hot_world =
            l2_hot_world_core::HotWorldEngine::new(DEFAULT_SPATIAL_CELL_SIZE).unwrap();
        let _ = hot_world.upsert_entity(l2_hot_world_core::EntitySpec {
            entity_id: pid,
            flags: FLAG_ALIVE,
            hp: 500.0,
            max_hp: 500.0,
            mp: 200.0,
            max_mp: 200.0,
            cp: 0.0,
            max_cp: 0.0,
            hp_regen: 0.0,
            mp_regen: 0.0,
            cp_regen: 0.0,
            x: 0.0,
            y: 0.0,
            z: -200.0,
            move_speed: 120.0,
            aggro_radius: 0.0,
            aggro_eligible_at_ms: 0,
            lod_tier: 0,
        });
        let mut state = WorldState {
            sim: WorldSim::default(),
            sessions: std::collections::HashMap::new(),
            char_to_conn: std::collections::HashMap::new(),
            hot_world,
            aoi_grid: SpatialGrid2D::new(DEFAULT_SPATIAL_CELL_SIZE).unwrap(),
            npc_world: super::super::npc_world::NpcWorld::new(1),
            ground_items: super::super::ground_items::GroundItemWorld::new(),
            geodata: super::super::geodata::NativeGeodata::new(std::path::PathBuf::new()),
            arena_duel: None,
            clock: MultiRateClock::new(1000),
            wall_clock: WallClock::new(),
            tick_count: 0,
            last_committed_pos: std::collections::HashMap::new(),
            last_checkpoint_ms: 1000,
            closing: false,
            scratch_combat_conns: Vec::new(),
            aoi_online_scratch: Vec::new(),
            aoi_scratch_ids: Vec::new(),
            aoi_desired_actors: std::collections::HashSet::new(),
            aoi_desired_npcs: std::collections::HashSet::new(),
            aoi_desired_ground_items: std::collections::HashSet::new(),
            aoi_arrived_actors: Vec::new(),
            aoi_departed_actors: Vec::new(),
            aoi_arrived_npcs: Vec::new(),
            aoi_departed_npcs: Vec::new(),
            aoi_arrived_ground_items: Vec::new(),
            aoi_departed_ground_items: Vec::new(),
        };
        let mut sess = ConnSession::new([0u8; 8]);
        sess.phase = ConnPhase::InWorld;
        sess.actor = Some(view);
        state.sessions.insert(1, sess);
        state.char_to_conn.insert(ch.id, 1);

        // Flat geodata region (20, 18) with block (1, 1) (x in [128..255], y in [128..255])
        // carrying two layers (-200 and -450) to verify overlapping water zones never bridge Z gaps.
        let mut index = vec![0i32; 65_536];
        let zb = (-200i16).to_le_bytes();
        let mut bytes = vec![0u8, zb[0], zb[1]];
        let ml_off = bytes.len() as i32;
        bytes.push(2u8);
        for _ in 0..64 {
            bytes.push(2u8);
            bytes.extend_from_slice(&(((((-200i16) / 8) as u16) << 4) | 0x0f).to_le_bytes());
            bytes.extend_from_slice(&(((((-450i16) / 8) as u16) << 4) | 0x0f).to_le_bytes());
        }
        index[(1 << 8) + 1] = ml_off;
        state.geodata.register_test_region(20, 18, index, bytes).unwrap();
        let cuboid = l2_world_data::zones::WaterZone {
            id: 1,
            shape: l2_world_data::zones::WaterZoneShape::Cuboid,
            min_x: 100,
            max_x: 200,
            min_y: 100,
            max_y: 200,
            min_z: -250,
            max_z: -100,
        };
        let npoly = l2_world_data::zones::WaterZone {
            id: 2,
            shape: l2_world_data::zones::WaterZoneShape::NPoly,
            min_x: 300,
            max_x: 400,
            min_y: 100,
            max_y: 200,
            min_z: -250,
            max_z: -100,
        };
        let overlap_low = l2_world_data::zones::WaterZone {
            id: 3,
            shape: l2_world_data::zones::WaterZoneShape::Cuboid,
            min_x: 130,
            max_x: 160,
            min_y: 130,
            max_y: 160,
            min_z: -500,
            max_z: -400,
        };
        let stamped = state.geodata.stamp_water_zone_static_fields(&[cuboid, npoly, overlap_low]);
        assert!(stamped > 0);
        let mut out = Vec::new();
        for (x, y, z, want) in [
            (150, 150, -200, true),
            (200, 150, -200, true),
            (201, 150, -200, false),
            (216, 150, -200, false),
            (99, 150, -200, false),
            (399, 150, -200, true),
            (400, 150, -200, false),
            (416, 150, -200, false),
            // Overlapping zones keep both intervals without bridging [-400, -250].
            (140, 140, -450, true),
            (140, 140, -150, true),
            (140, 140, -300, false),
        ] {
            let _ = state.hot_world.set_position(pid, x as f32, y as f32, z as f32);
            sync_water_state(&wd, &mut state, 1, x, y, z, 1_000, &mut out);
            assert_eq!(
                state.sessions[&1].in_water, want,
                "water state mismatch at ({x}, {y}, {z})"
            );
        }
    }

    #[test]
    fn validate_position_ignores_spoofed_vehicle_id_for_underground_check() {
        let (_tmp, runtime) = super::super::clan::tests::setup_clan_runtime("spoof_vehicle_id");
        let mut state = runtime.state.lock().unwrap();
        let char_id = super::super::clan::tests::spawn_clan_player(
            &runtime,
            &mut state,
            1,
            "headless-account-1",
            "HeadlessChar1",
            20,
        );
        let pid = char_id as u32;
        let mut index = vec![0i32; 65_536];
        let zb = 0i16.to_le_bytes();
        let bytes = vec![0u8, zb[0], zb[1]];
        index[0] = 0;
        state.geodata.register_test_region(20, 18, index, bytes).unwrap();
        let _ = state.hot_world.set_position(pid, 100.0, 100.0, 0.0);
        if let Some(s) = state.sessions.get_mut(&1) {
            s.pending_appear = None;
            s.teleport_pending_until_ms = 0;
            s.falling_until_ms = 0;
        }
        let mut out = Vec::new();
        // Client sends spoofed vehicle_id=99 with z=-200 (200u underground below floor_z=0).
        runtime.on_validate_position(&mut state, 1, 100, 100, -200, 0, 99, &mut out);
        let snap = state.hot_world.get_entity(pid).unwrap();
        assert!(
            snap.z >= -1.0,
            "spoofed vehicle_id must not bypass underground snap, got z={}",
            snap.z
        );
    }

    #[test]
    fn char_info_swimming_bit_and_sync_water_state_broadcast() {
        let wd = Arc::new(LoadedWorldData::minimal_builtin());
        let temp = super::super::tests::TempDirGuard::new("char_info_swim_bit");
        let (mut raw_store, _) = WorldStore::open(&temp.path.join("world.sqlite")).unwrap();
        raw_store.set_world_data(Arc::clone(&wd));
        raw_store.ensure_account("headless-account-2", "test").unwrap();
        let ch = raw_store
            .create_character(NewCharacterSpec {
                username: "headless-account-2".to_string(),
                name: "HeadlessChar2".to_string(),
                class_id: 0,
                race: 0,
                sex: 0,
                face: 0,
                hair: 0,
                hair_color: 0,
                level: 1,
                hp: 100.0,
                max_hp: 100.0,
                mp: 100.0,
                max_mp: 100.0,
                cp: 0.0,
                max_cp: 0.0,
                loc_x: 0,
                loc_y: 0,
                loc_z: 0,
                starter_items: vec![],
                starter_skills: vec![],
                starter_shortcuts: vec![],
            })
            .unwrap();
        let (_, view) = build_user_info_and_view(&ch, &wd, 0);
        let dry = build_char_info_packet_with_swimming(&view, 0, 0, 0, false, false);
        let wet = build_char_info_packet_with_swimming(&view, 0, 0, 0, false, true);
        let diff_positions: Vec<usize> = dry
            .iter()
            .zip(wet.iter())
            .enumerate()
            .filter_map(|(i, (a, b))| (a != b).then_some(i))
            .collect();
        assert_eq!(diff_positions.len(), 1, "swimming flag flips exactly 1 byte: {diff_positions:?}");
        assert_eq!(dry[diff_positions[0]], 0);
        assert_eq!(wet[diff_positions[0]], 1);
    }

    #[test]
    fn hybrid_rwv1_to_l2j_water_surface_cross_clamps_without_wall() {
        let wd = Arc::new(LoadedWorldData::minimal_builtin());
        let temp = super::super::tests::TempDirGuard::new("hybrid_rwv1_water_seam");
        let (mut raw_store, _) = WorldStore::open(&temp.path.join("world.sqlite")).unwrap();
        raw_store.set_world_data(Arc::clone(&wd));
        raw_store.ensure_account("headless-account-3", "test").unwrap();
        let ch = raw_store
            .create_character(NewCharacterSpec {
                username: "headless-account-3".to_string(),
                name: "HeadlessChar3".to_string(),
                class_id: 0,
                race: 0,
                sex: 0,
                face: 0,
                hair: 0,
                hair_color: 0,
                level: 10,
                hp: 500.0,
                max_hp: 500.0,
                mp: 200.0,
                max_mp: 200.0,
                cp: 0.0,
                max_cp: 0.0,
                loc_x: 32_500,
                loc_y: 500,
                loc_z: -3_765,
                starter_items: vec![],
                starter_skills: vec![],
                starter_shortcuts: vec![],
            })
            .unwrap();
        let pid = ch.id as u32;
        let (_, view) = build_user_info_and_view(&ch, &wd, 0);
        let mut hot_world =
            l2_hot_world_core::HotWorldEngine::new(DEFAULT_SPATIAL_CELL_SIZE).unwrap();
        let _ = hot_world.upsert_entity(l2_hot_world_core::EntitySpec {
            entity_id: pid,
            flags: FLAG_ALIVE,
            hp: 500.0,
            max_hp: 500.0,
            mp: 200.0,
            max_mp: 200.0,
            cp: 0.0,
            max_cp: 0.0,
            hp_regen: 0.0,
            mp_regen: 0.0,
            cp_regen: 0.0,
            x: 32_500.0,
            y: 500.0,
            z: -3_765.0,
            move_speed: 120.0,
            aggro_radius: 0.0,
            aggro_eligible_at_ms: 0,
            lod_tier: 0,
        });
        let mut state = WorldState {
            sim: WorldSim::default(),
            sessions: std::collections::HashMap::new(),
            char_to_conn: std::collections::HashMap::new(),
            hot_world,
            aoi_grid: SpatialGrid2D::new(DEFAULT_SPATIAL_CELL_SIZE).unwrap(),
            npc_world: super::super::npc_world::NpcWorld::new(1),
            ground_items: super::super::ground_items::GroundItemWorld::new(),
            geodata: super::super::geodata::NativeGeodata::new_with_format(
                std::path::PathBuf::new(),
                super::super::geodata::GeodataFormat::L2g2,
            ),
            arena_duel: None,
            clock: MultiRateClock::new(1000),
            wall_clock: WallClock::new(),
            tick_count: 0,
            last_committed_pos: std::collections::HashMap::new(),
            last_checkpoint_ms: 1000,
            closing: false,
            scratch_combat_conns: Vec::new(),
            aoi_online_scratch: Vec::new(),
            aoi_scratch_ids: Vec::new(),
            aoi_desired_actors: std::collections::HashSet::new(),
            aoi_desired_npcs: std::collections::HashSet::new(),
            aoi_desired_ground_items: std::collections::HashSet::new(),
            aoi_arrived_actors: Vec::new(),
            aoi_departed_actors: Vec::new(),
            aoi_arrived_npcs: Vec::new(),
            aoi_departed_npcs: Vec::new(),
            aoi_arrived_ground_items: Vec::new(),
            aoi_departed_ground_items: Vec::new(),
        };
        let mut sess = ConnSession::new([0u8; 8]);
        sess.phase = ConnPhase::InWorld;
        sess.actor = Some(view);
        sess.in_water = true;
        state.sessions.insert(1, sess);
        state.char_to_conn.insert(ch.id, 1);

        // Region (20, 18) (`x=0..32768`) as `.l2g2` with seabed at raw `-4682` (server `-4656`)
        // and RWV1 water volume raw `[-4780, -3780]` -> server `[-4754, -3754]`.
        let tris = [
            [[0.0f32, 0.0, -4_682.0], [32_768.0, 0.0, -4_682.0], [32_768.0, 32_768.0, -4_682.0]],
            [[0.0f32, 0.0, -4_682.0], [32_768.0, 32_768.0, -4_682.0], [0.0, 32_768.0, -4_682.0]],
        ];
        let mut rwv1 = Vec::new();
        rwv1.extend_from_slice(b"RWV1");
        rwv1.extend_from_slice(&[1u8, 20, 18, 0]);
        rwv1.extend_from_slice(&1u32.to_le_bytes());
        rwv1.extend_from_slice(&0u32.to_le_bytes());
        for v in [0.0f32, 0.0, -4_780.0, 32_768.0, 32_768.0, -3_780.0] {
            rwv1.extend_from_slice(&v.to_le_bytes());
        }
        rwv1.extend_from_slice(&[0u8, 0, 0, 0]);
        rwv1.extend_from_slice(&(-3_780.0f32).to_le_bytes());
        rwv1.extend_from_slice(&0.0f32.to_le_bytes());
        rwv1.extend_from_slice(&0.0f32.to_le_bytes());
        rwv1.extend_from_slice(&4u32.to_le_bytes());
        for [px, py] in [[0.0f32, 0.0], [32_768.0, 0.0], [32_768.0, 32_768.0], [0.0, 32_768.0]] {
            rwv1.extend_from_slice(&px.to_le_bytes());
            rwv1.extend_from_slice(&py.to_le_bytes());
        }
        let crc32 = |bytes: &[u8]| -> u32 {
            let mut crc = !0u32;
            for &b in bytes {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    crc = if (crc & 1) != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
                }
            }
            !crc
        };
        let mut bvh = Vec::new();
        bvh.extend_from_slice(&6u32.to_le_bytes());
        bvh.extend_from_slice(&2u32.to_le_bytes());
        bvh.extend_from_slice(&1u32.to_le_bytes());
        bvh.extend_from_slice(&(0x02u32 | 0x04u32).to_le_bytes());
        for v in [0.0f32, 0.0, -4_682.0, 32_768.0, 32_768.0, -4_682.0] {
            bvh.extend_from_slice(&v.to_le_bytes());
        }
        bvh.extend_from_slice(&0.0f32.to_le_bytes());
        bvh.extend_from_slice(&0u32.to_le_bytes());
        for tri in tris {
            for p in tri {
                for c in p {
                    bvh.extend_from_slice(&c.to_le_bytes());
                }
            }
        }
        for i in 0..6u32 {
            bvh.extend_from_slice(&i.to_le_bytes());
        }
        for v in [0.0f32, 0.0, -4_682.0, 32_768.0, 32_768.0, -4_682.0] {
            bvh.extend_from_slice(&v.to_le_bytes());
        }
        bvh.extend_from_slice(&0u32.to_le_bytes());
        bvh.extend_from_slice(&2u32.to_le_bytes());
        let sections = [(0x0002u16, 1u16, bvh), (0x0004u16, 0u16, rwv1)];
        let dir_end = 64 + sections.len() * 24;
        let mut cursor = dir_end;
        let mut entries = Vec::new();
        for (kind, flags, payload) in &sections {
            let off = (cursor + 7) & !7;
            entries.push((*kind, *flags, crc32(payload), off as u64, payload.len() as u32));
            cursor = off + payload.len();
        }
        let mut reg_bytes = vec![0u8; cursor];
        for (e, (_, _, payload)) in entries.iter().zip(sections.iter()) {
            let s = e.3 as usize;
            reg_bytes[s..s + payload.len()].copy_from_slice(payload);
        }
        let payload_crc = crc32(&reg_bytes[dir_end..]);
        for (i, e) in entries.iter().enumerate() {
            let p = 64 + i * 24;
            reg_bytes[p..p + 2].copy_from_slice(&e.0.to_le_bytes());
            reg_bytes[p + 2..p + 4].copy_from_slice(&e.1.to_le_bytes());
            reg_bytes[p + 4..p + 8].copy_from_slice(&e.2.to_le_bytes());
            reg_bytes[p + 8..p + 16].copy_from_slice(&e.3.to_le_bytes());
            reg_bytes[p + 16..p + 20].copy_from_slice(&e.4.to_le_bytes());
            reg_bytes[p + 20..p + 24].copy_from_slice(&e.4.to_le_bytes());
        }
        reg_bytes[0..4].copy_from_slice(b"L2G2");
        reg_bytes[4..6].copy_from_slice(&1u16.to_le_bytes());
        reg_bytes[10] = 20;
        reg_bytes[11] = 18;
        reg_bytes[14] = 16;
        reg_bytes[15] = 4;
        reg_bytes[16..18].copy_from_slice(&4500u16.to_le_bytes());
        reg_bytes[18..20].copy_from_slice(&46u16.to_le_bytes());
        reg_bytes[20..22].copy_from_slice(&(entries.len() as u16).to_le_bytes());
        reg_bytes[28..32].copy_from_slice(&payload_crc.to_le_bytes());
        let total_len = reg_bytes.len() as u64;
        reg_bytes[32..40].copy_from_slice(&total_len.to_le_bytes());
        reg_bytes[48..52].copy_from_slice(&(-4_682i32).to_le_bytes());
        reg_bytes[52..56].copy_from_slice(&1u32.to_le_bytes());
        let hcrc = crc32(&reg_bytes[0..64]);
        reg_bytes[24..28].copy_from_slice(&hcrc.to_le_bytes());
        let reg_l2g2 =
            Arc::new(super::geodata::L2g2Region::from_bytes(&reg_bytes).expect("decode rwv1 l2g2"));
        state.geodata.register_test_l2g2_region(20, 18, reg_l2g2);

        // Neighbor (21, 18) (`x=32768..65536`) as `.l2j` seabed `-4656` + server-frame water zone `-4754..-3754`
        // (shifted +26u by data_loader::load_water_zones from raw c4_water_zones `-4780..-3780`).
        let l2j_idx = vec![0i32; 65_536];
        let zb = (-4_656i16).to_le_bytes();
        state
            .geodata
            .register_test_region(21, 18, l2j_idx, vec![0u8, zb[0], zb[1]])
            .unwrap();
        let l2j_zone = [l2_world_data::zones::WaterZone {
            id: 9001,
            shape: l2_world_data::zones::WaterZoneShape::Cuboid,
            min_x: 32_768,
            max_x: 65_536,
            min_y: 0,
            max_y: 32_768,
            min_z: -4_754,
            max_z: -3_754,
        }];
        let move_dest = |cmds: &[OutboundCmd]| -> Option<(i32, i32, i32)> {
            cmds.iter().find_map(|cmd| {
                let OutboundCmd::Send(_, frame) = cmd else { return None };
                let body = unframe_body(frame).ok()?;
                (body.first() == Some(&0x01) && body.len() >= 17).then(|| {
                    (
                        i32::from_le_bytes([body[5], body[6], body[7], body[8]]),
                        i32::from_le_bytes([body[9], body[10], body[11], body[12]]),
                        i32::from_le_bytes([body[13], body[14], body[15], body[16]]),
                    )
                })
            })
        };
        let mut out = Vec::new();
        // Forward: RWV1 (-3754) at z=-3765 -> .l2j (-3754) at z=-3765 passes cleanly without double-shift!
        assert!(start_player_move_to(&mut state, 1, 33_100, 500, -3_765, &l2j_zone, &mut out));
        let fwd_dest = move_dest(&out).expect("MoveToLocation emitted");
        assert_eq!(fwd_dest, (33_100, 500, -3_765), "must preserve z=-3765 under aligned -3754 .l2j surface");
        // Verify surface click at -3754 stays aligned at -3754 and sync_water_state keeps in_water=true.
        let _ = state.hot_world.set_position(pid, 33_100.0, 500.0, -3_754.0);
        let mut wd_zones = LoadedWorldData::minimal_builtin();
        wd_zones.water_zones = l2j_zone.to_vec();
        sync_water_state(&wd_zones, &mut state, 1, 33_100, 500, -3_754, 2_000, &mut out);
        assert!(state.sessions[&1].in_water, "swimmer must remain wet at server-frame surface -3754");

        // Reverse: .l2j at z=-3754 -> RWV1 at z=-3765 must pass cleanly!
        out.clear();
        assert!(start_player_move_to(&mut state, 1, 32_500, 500, -3_765, &l2j_zone, &mut out));
        assert_eq!(move_dest(&out), Some((32_500, 500, -3_765)));
    }

    fn make_water_move_test_state(
        label: &str,
        loc_x: i32,
        loc_y: i32,
        loc_z: i32,
    ) -> (super::super::tests::TempDirGuard, Arc<LoadedWorldData>, Arc<Mutex<WorldStore>>, WorldState, u64, i64) {
        let wd = Arc::new(LoadedWorldData::minimal_builtin());
        let temp = super::super::tests::TempDirGuard::new(label);
        let (mut raw_store, _) = WorldStore::open(&temp.path.join("world.sqlite")).unwrap();
        raw_store.set_world_data(Arc::clone(&wd));
        raw_store.ensure_account("headless_water", "test").unwrap();
        let ch = raw_store
            .create_character(NewCharacterSpec {
                username: "headless_water".to_string(),
                name: "HeadlessWater".to_string(),
                class_id: 0,
                race: 0,
                sex: 0,
                face: 0,
                hair: 0,
                hair_color: 0,
                level: 20,
                hp: 500.0,
                max_hp: 500.0,
                mp: 200.0,
                max_mp: 200.0,
                cp: 100.0,
                max_cp: 100.0,
                loc_x,
                loc_y,
                loc_z,
                starter_items: vec![],
                starter_skills: vec![],
                starter_shortcuts: vec![],
            })
            .unwrap();
        let char_id = ch.id;
        let pid = char_id as u32;
        let (_, view) = build_user_info_and_view(&ch, &wd, 0);
        let mut hot_world =
            l2_hot_world_core::HotWorldEngine::new(DEFAULT_SPATIAL_CELL_SIZE).unwrap();
        let _ = hot_world.upsert_entity(l2_hot_world_core::EntitySpec {
            entity_id: pid,
            flags: FLAG_ALIVE | FLAG_REAL_PLAYER,
            hp: 500.0,
            max_hp: 500.0,
            mp: 200.0,
            max_mp: 200.0,
            cp: 100.0,
            max_cp: 100.0,
            hp_regen: 0.0,
            mp_regen: 0.0,
            cp_regen: 0.0,
            x: loc_x as f32,
            y: loc_y as f32,
            z: loc_z as f32,
            move_speed: view.run_speed as f32,
            aggro_radius: 0.0,
            aggro_eligible_at_ms: 0,
            lod_tier: 0,
        });
        let mut state = WorldState {
            sim: WorldSim::default(),
            sessions: HashMap::new(),
            char_to_conn: HashMap::new(),
            hot_world,
            aoi_grid: SpatialGrid2D::new(DEFAULT_SPATIAL_CELL_SIZE).unwrap(),
            npc_world: NpcWorld::new(1),
            ground_items: GroundItemWorld::new(),
            geodata: geodata::NativeGeodata::new(std::path::PathBuf::new()),
            arena_duel: None,
            clock: MultiRateClock::new(1_000),
            wall_clock: WallClock::new(),
            tick_count: 0,
            last_committed_pos: HashMap::new(),
            last_checkpoint_ms: 1_000,
            closing: false,
            scratch_combat_conns: Vec::new(),
            aoi_online_scratch: Vec::new(),
            aoi_scratch_ids: Vec::new(),
            aoi_desired_actors: HashSet::new(),
            aoi_desired_npcs: HashSet::new(),
            aoi_desired_ground_items: HashSet::new(),
            aoi_arrived_actors: Vec::new(),
            aoi_departed_actors: Vec::new(),
            aoi_arrived_npcs: Vec::new(),
            aoi_departed_npcs: Vec::new(),
            aoi_arrived_ground_items: Vec::new(),
            aoi_departed_ground_items: Vec::new(),
        };
        let mut sess = ConnSession::new([0u8; 8]);
        sess.phase = ConnPhase::InWorld;
        sess.actor = Some(view);
        state.sessions.insert(1, sess);
        state.char_to_conn.insert(char_id, 1);
        let store = Arc::new(Mutex::new(raw_store));
        (temp, wd, store, state, 1, char_id)
    }

    fn first_move_dest(cmds: &[OutboundCmd]) -> Option<(i32, i32, i32)> {
        cmds.iter().find_map(|cmd| {
            let OutboundCmd::Send(_, frame) = cmd else { return None };
            let body = unframe_body(frame).ok()?;
            (body.first() == Some(&0x01) && body.len() >= 17).then(|| {
                (
                    i32::from_le_bytes([body[5], body[6], body[7], body[8]]),
                    i32::from_le_bytes([body[9], body[10], body[11], body[12]]),
                    i32::from_le_bytes([body[13], body[14], body[15], body[16]]),
                )
            })
        })
    }

    #[test]
    fn surface_swim_stays_at_surface_and_uses_swim_speed() {
        let (_tmp, _wd, _store, mut state, conn_id, char_id) =
            make_water_move_test_state("surface_swim_stay", 100, 100, -3_780);
        let pid = char_id as u32;
        // Block (0, 0) [x=0..127] and (1..5, 0): shallow seabed -3800 (depth 20u = Wading).
        // Row by=1 [y=128..255]: seabed -3840 (depth 60u > 48u, within 64u) = SurfaceSwim.
        let mut idx = vec![0i32; 65_536];
        let zb_shallow = (-3_800i16).to_le_bytes();
        let mut bytes = vec![0u8, zb_shallow[0], zb_shallow[1]];
        let deep60_off = bytes.len() as i32;
        bytes.push(0u8);
        bytes.extend_from_slice(&(-3_840i16).to_le_bytes());
        for bx in 0..16usize {
            idx[(bx << 8) + 1] = deep60_off;
        }
        state
            .geodata
            .register_test_region(20, 18, idx, bytes)
            .unwrap();
        let water = [l2_world_data::zones::WaterZone {
            id: 10,
            shape: l2_world_data::zones::WaterZoneShape::Cuboid,
            min_x: 0,
            max_x: 2_000,
            min_y: 0,
            max_y: 2_000,
            min_z: -4_500,
            max_z: -3_780,
        }];
        let swim_spd = state.sessions[&conn_id].actor.as_ref().unwrap().swim_speed;
        let run_spd = state.sessions[&conn_id].actor.as_ref().unwrap().run_speed;
        assert_ne!(swim_spd, run_spd, "positive control requires distinct swim/run speeds");

        // Depth 20u (<= 48u) stays Wading: walk/run speed, feet on bed -3800, no swim.
        let mut out = Vec::new();
        assert!(start_player_move_to(&mut state, conn_id, 600, 100, -3_780, &water, &mut out));
        assert_eq!(first_move_dest(&out), Some((600, 100, -3_800)));
        assert_eq!(state.hot_world.get_entity(pid).unwrap().move_speed, run_spd as f32);

        // Depth 60u (> 48u, still < 64u) enters SurfaceSwim: stays at -3780 at swim_speed.
        let _ = state.hot_world.set_position(pid, 100.0, 180.0, -3_780.0);
        out.clear();
        assert!(start_player_move_to(&mut state, conn_id, 600, 180, -3_780, &water, &mut out));
        assert_eq!(first_move_dest(&out), Some((600, 180, -3_780)));
        assert_eq!(state.hot_world.get_entity(pid).unwrap().move_speed, swim_spd as f32);
    }

    #[test]
    fn surface_band_click_stays_in_swim_while_above_band_flying_and_dock_stay_dry() {
        let (_tmp, _wd, _store, mut state, conn_id, char_id) =
            make_water_move_test_state("surface_band_move", 100, 100, -3_780);
        let pid = char_id as u32;
        // Deep seabed at -4656 (>128u below surface -3780), plus a low dock block at x=1280..1408 (-3770).
        let mut idx = vec![0i32; 65_536];
        let zb = (-4_656i16).to_le_bytes();
        let mut bytes = vec![0u8, zb[0], zb[1]];
        let dock_off = bytes.len() as i32;
        bytes.push(0u8);
        bytes.extend_from_slice(&(-3_770i16).to_le_bytes());
        let bx = (1_300i32.rem_euclid(32_768) >> 7) as usize;
        let by = (100i32.rem_euclid(32_768) >> 7) as usize;
        idx[(bx << 8) + by] = dock_off;
        state.geodata.register_test_region(20, 18, idx, bytes).unwrap();
        let water = [l2_world_data::zones::WaterZone {
            id: 11,
            shape: l2_world_data::zones::WaterZoneShape::Cuboid,
            min_x: 0,
            max_x: 2_000,
            min_y: 0,
            max_y: 2_000,
            min_z: -4_780,
            max_z: -3_780,
        }];
        let swim_spd = state.sessions[&conn_id].actor.as_ref().unwrap().swim_speed;
        let run_spd = state.sessions[&conn_id].actor.as_ref().unwrap().run_speed;
        state.sessions.get_mut(&conn_id).unwrap().in_water = true;

        // +1u, +10u, and +16u above water surface (-3780) stay in surface swim and clamp to -3780.
        for click_z in [-3_779, -3_770, -3_764] {
            let mut out = Vec::new();
            assert!(
                start_player_move_to(&mut state, conn_id, 500, 100, click_z, &water, &mut out),
                "click_z={click_z} inside +16u band must stay in swim"
            );
            assert_eq!(first_move_dest(&out), Some((500, 100, -3_780)));
            assert_eq!(state.hot_world.get_entity(pid).unwrap().move_speed, swim_spd as f32);
        }

        // +17u above surface (-3763) exceeds band -> dry land max_z_diff=128 rejects over deep seabed.
        let mut out_over = Vec::new();
        assert!(!start_player_move_to(&mut state, conn_id, 500, 100, -3_763, &water, &mut out_over));

        // Low dock sitting +10u above surface (-3770) stays dry (ground walk at run_speed, z=-3770).
        let _ = state.hot_world.set_position(pid, 1_300.0, 100.0, -3_770.0);
        state.sessions.get_mut(&conn_id).unwrap().in_water = false;
        let mut out_dock = Vec::new();
        assert!(start_player_move_to(&mut state, conn_id, 1_350, 100, -3_770, &water, &mut out_dock));
        assert_eq!(first_move_dest(&out_dock), Some((1_350, 100, -3_770)));
        assert_eq!(state.hot_world.get_entity(pid).unwrap().move_speed, run_spd as f32);

        // Flying wyvern stays dry/flying even at +10u above surface.
        let _ = state.hot_world.set_position(pid, 100.0, 100.0, -3_770.0);
        state.sessions.get_mut(&conn_id).unwrap().mount_npc_id =
            l2_siege_core::rules::WYVERN_NPC_ID;
        let mut out_fly = Vec::new();
        assert!(start_player_move_to(&mut state, conn_id, 500, 100, -3_770, &water, &mut out_fly));
        assert_eq!(first_move_dest(&out_fly), Some((500, 100, -3_770)));
        assert_eq!(state.hot_world.get_entity(pid).unwrap().move_speed, run_spd as f32);
    }

    #[test]
    fn vertical_ascent_from_seabed_toward_surface_succeeds() {
        let (_tmp, _wd, _store, mut state, conn_id, char_id) =
            make_water_move_test_state("vertical_ascent", 300, 300, -4_400);
        let pid = char_id as u32;
        let zb = (-4_400i16).to_le_bytes();
        state
            .geodata
            .register_test_region(20, 18, vec![0i32; 65_536], vec![0u8, zb[0], zb[1]])
            .unwrap();
        let water = [l2_world_data::zones::WaterZone {
            id: 12,
            shape: l2_world_data::zones::WaterZoneShape::Cuboid,
            min_x: 0,
            max_x: 2_000,
            min_y: 0,
            max_y: 2_000,
            min_z: -4_780,
            max_z: -3_780,
        }];
        let swim_spd = state.sessions[&conn_id].actor.as_ref().unwrap().swim_speed;
        state.sessions.get_mut(&conn_id).unwrap().in_water = true;

        // Pure vertical ascent straight up to +10u above surface clamps cleanly to -3780 at swim_speed.
        let mut out = Vec::new();
        assert!(start_player_move_to(&mut state, conn_id, 300, 300, -3_770, &water, &mut out));
        assert_eq!(first_move_dest(&out), Some((300, 300, -3_780)));
        assert_eq!(state.hot_world.get_entity(pid).unwrap().move_speed, swim_spd as f32);

        // Diagonal upward ascent from depth to surface also succeeds cleanly.
        out.clear();
        assert!(start_player_move_to(&mut state, conn_id, 600, 400, -3_780, &water, &mut out));
        assert_eq!(first_move_dest(&out), Some((600, 400, -3_780)));
        assert_eq!(state.hot_world.get_entity(pid).unwrap().move_speed, swim_spd as f32);
    }

    #[test]
    fn partial_dry_wet_legs_and_mid_leg_sync_water_state() {
        let (_tmp, wd_base, store, mut state, conn_id, char_id) =
            make_water_move_test_state("partial_dry_wet", 100, 100, -3_780);
        let pid = char_id as u32;
        // Dry beach for x < 256 at z = -3780; deep seabed -4656 for x >= 256 (cliff drop!).
        // Elevated pier/cliff at x=128..256, y=512..640 at z = -3624 (156u above water).
        let mut idx = vec![0i32; 65_536];
        let zb = (-4_656i16).to_le_bytes();
        let mut bytes = vec![0u8, zb[0], zb[1]];
        let beach_off = bytes.len() as i32;
        bytes.push(0u8);
        bytes.extend_from_slice(&(-3_780i16).to_le_bytes());
        let cliff_off = bytes.len() as i32;
        bytes.push(0u8);
        bytes.extend_from_slice(&(-3_624i16).to_le_bytes());
        for by in 0..4usize {
            idx[by] = beach_off;
            idx[(1 << 8) + by] = beach_off;
        }
        idx[(1 << 8) + 4] = cliff_off;
        state.geodata.register_test_region(20, 18, idx, bytes).unwrap();
        let water = [l2_world_data::zones::WaterZone {
            id: 13,
            shape: l2_world_data::zones::WaterZoneShape::Cuboid,
            min_x: 256,
            max_x: 2_000,
            min_y: 0,
            max_y: 2_000,
            min_z: -4_780,
            max_z: -3_780,
        }];
        let swim_spd = state.sessions[&conn_id].actor.as_ref().unwrap().swim_speed;
        let run_spd = state.sessions[&conn_id].actor.as_ref().unwrap().run_speed;

        // 1. Dry -> wet across steep drop: reaches surface -3780 (NOT seabed -4656) at swim_speed.
        let mut out = Vec::new();
        assert!(start_player_move_to(&mut state, conn_id, 600, 100, -3_780, &water, &mut out));
        assert_eq!(first_move_dest(&out), Some((600, 100, -3_780)));
        assert_eq!(state.hot_world.get_entity(pid).unwrap().move_speed, swim_spd as f32);

        // 2. Wet (above deep seabed -4656) -> dry beach (-3780): succeeds onto beach (not blocked by seabed).
        let _ = state.hot_world.set_position(pid, 600.0, 100.0, -3_780.0);
        state.sessions.get_mut(&conn_id).unwrap().in_water = true;
        out.clear();
        assert!(start_player_move_to(&mut state, conn_id, 100, 100, -3_780, &water, &mut out));
        assert_eq!(first_move_dest(&out), Some((100, 100, -3_780)));

        // 3. Wet -> elevated cliff/pier (+156u above water) clamps before cliff instead of climbing out of water.
        let _ = state.hot_world.set_position(pid, 600.0, 560.0, -3_780.0);
        out.clear();
        assert!(start_player_move_to(&mut state, conn_id, 180, 560, -3_624, &water, &mut out));
        let cliff_dest = first_move_dest(&out).expect("clamped move emitted");
        assert!(cliff_dest.0 >= 255, "swimmer must clamp outside elevated cliff/pier, got {cliff_dest:?}");

        // 4. Mid-leg sync_water_state via tick_drowning flips in_water, emits SetupGauge, and updates speed.
        let _ = wd_base;
        let mut wd = LoadedWorldData::minimal_builtin();
        wd.water_zones = water.to_vec();
        // Add a viewer so we also verify CharInfo (0x03) broadcast on mid-leg flip.
        let viewer_id = 999_001i64;
        let viewer_conn = 2u64;
        let mut viewer_sess = ConnSession::new([0u8; 8]);
        viewer_sess.phase = ConnPhase::InWorld;
        state.sessions.insert(viewer_conn, viewer_sess);
        state.char_to_conn.insert(viewer_id, viewer_conn);
        state.sessions.get_mut(&conn_id).unwrap().known_actors.insert(viewer_id);
        state.sessions.get_mut(&conn_id).unwrap().in_water = false;
        let _ = state.hot_world.set_position(pid, 200.0, 100.0, -3_780.0);
        let _ = state.hot_world.set_destination(pid, 600.0, 100.0, -3_780.0, run_spd as f32);

        // Step across x=256 boundary mid-leg at surface (still moving, not arrived):
        // enters SurfaceSwim (in_water=true, swim_speed, CharInfo), NO breath bar yet.
        let _ = state.hot_world.set_position(pid, 300.0, 100.0, -3_780.0);
        out.clear();
        tick_drowning(&wd, &store, &mut state, 2_000, &mut out);
        assert!(state.sessions[&conn_id].in_water, "mid-leg entry must flip in_water=true");
        assert_eq!(
            state.sessions[&conn_id].liquid_status,
            l2_geodata_core::LiquidStatus::SurfaceSwim
        );
        assert_eq!(state.hot_world.get_entity(pid).unwrap().move_speed, swim_spd as f32);
        let self_ops: Vec<u8> = out
            .iter()
            .filter_map(|c| match c {
                OutboundCmd::Send(cid, frame) if *cid == conn_id => unframe_body(frame).ok()?.first().copied(),
                _ => None,
            })
            .collect();
        let viewer_ops: Vec<u8> = out
            .iter()
            .filter_map(|c| match c {
                OutboundCmd::Send(cid, frame) if *cid == viewer_conn => unframe_body(frame).ok()?.first().copied(),
                _ => None,
            })
            .collect();
        assert!(
            !self_ops.contains(&0x6d),
            "SurfaceSwim at surface (eyes above water) must not emit SetupGauge, got {self_ops:?}"
        );
        assert!(viewer_ops.contains(&0x03), "expected CharInfo broadcast on mid-leg water entry, got {viewer_ops:?}");

        // Diving so eyes drop below -3780 enters Submerged and emits SetupGauge (0x6d).
        let _ = state.hot_world.set_position(pid, 300.0, 100.0, -3_860.0);
        out.clear();
        tick_drowning(&wd, &store, &mut state, 2_050, &mut out);
        assert_eq!(
            state.sessions[&conn_id].liquid_status,
            l2_geodata_core::LiquidStatus::Submerged
        );
        assert_eq!(setup_gauges_in(&out, conn_id), vec![(2, 60_000, 60_000)]);

        // Surfacing back to -3780 dismisses breath gauge while keeping SurfaceSwim (in_water=true).
        let _ = state.hot_world.set_position(pid, 300.0, 100.0, -3_780.0);
        out.clear();
        tick_drowning(&wd, &store, &mut state, 2_080, &mut out);
        assert!(state.sessions[&conn_id].in_water);
        assert_eq!(
            state.sessions[&conn_id].liquid_status,
            l2_geodata_core::LiquidStatus::SurfaceSwim
        );
        assert_eq!(setup_gauges_in(&out, conn_id), vec![(2, 0, 0)]);

        // Now step back onto dry beach mid-leg and verify exit flip + speed restore.
        let _ = state.hot_world.set_destination(pid, 50.0, 100.0, -3_780.0, swim_spd as f32);
        let _ = state.hot_world.set_position(pid, 200.0, 100.0, -3_780.0);
        out.clear();
        tick_drowning(&wd, &store, &mut state, 2_100, &mut out);
        assert!(!state.sessions[&conn_id].in_water, "mid-leg exit must flip in_water=false");
        assert_eq!(
            state.sessions[&conn_id].liquid_status,
            l2_geodata_core::LiquidStatus::Dry
        );
        assert_eq!(state.hot_world.get_entity(pid).unwrap().move_speed, run_spd as f32);
    }

    #[test]
    fn validate_position_uses_static_water_on_l2j_else_branch() {
        let (_tmp, runtime) = super::super::clan::tests::setup_clan_runtime("val_static_water");
        let mut state = runtime.state.lock().unwrap();
        let char_id = super::super::clan::tests::spawn_clan_player(
            &runtime,
            &mut state,
            1,
            "headless-val-water",
            "HeadlessValW",
            20,
        );
        let pid = char_id as u32;
        // Flat floor at z = -100 with stamped static water box [-400, -100] and EMPTY water_zones.
        let zb = (-100i16).to_le_bytes();
        state
            .geodata
            .register_test_region(20, 18, vec![0i32; 65_536], vec![0u8, zb[0], zb[1]])
            .unwrap();
        let stamped = state.geodata.stamp_water_zone_static_fields(&[l2_world_data::zones::WaterZone {
            id: 55,
            shape: l2_world_data::zones::WaterZoneShape::Cuboid,
            min_x: 0,
            max_x: 1_000,
            min_y: 0,
            max_y: 1_000,
            min_z: -400,
            max_z: -100,
        }]);
        assert!(stamped > 0);
        let _ = state.hot_world.set_position(pid, 200.0, 200.0, -100.0);
        if let Some(s) = state.sessions.get_mut(&1) {
            s.pending_appear = None;
            s.teleport_pending_until_ms = 0;
            s.falling_until_ms = 0;
            s.in_water = false;
        }
        let mut out = Vec::new();
        // Swimmer reports z=-250 inside stamped static water box (150u below floor -100):
        // must NOT snap up to -100 (else-branch checks is_in_static_water!).
        runtime.on_validate_position(&mut state, 1, 200, 200, -250, 0, 0, &mut out);
        assert_eq!(state.hot_world.get_entity(pid).unwrap().z, -250.0);

        // Negative control: same underground offset outside stamped static water snaps back to -100.
        if let Some(s) = state.sessions.get_mut(&1) {
            s.in_water = false;
            s.drown_at_ms = None;
            s.next_drown_tick_ms = None;
        }
        let _ = state.hot_world.set_position(pid, 1_500.0, 200.0, -100.0);
        out.clear();
        runtime.on_validate_position(&mut state, 1, 1_500, 200, -250, 0, 0, &mut out);
        assert!(
            state.hot_world.get_entity(pid).unwrap().z >= -101.0,
            "dry underground position must still snap to floor -100, got z={}",
            state.hot_world.get_entity(pid).unwrap().z
        );
    }

    #[test]
    fn on_stop_move_rejects_immobile_and_virtual_obstacle() {
        let (_tmp, runtime) = super::super::clan::tests::setup_clan_runtime("stop_move_guards");
        let mut state = runtime.state.lock().unwrap();
        let char_id = super::super::clan::tests::spawn_clan_player(
            &runtime,
            &mut state,
            1,
            "headless-stop-1",
            "HeadlessStop1",
            20,
        );
        let pid = char_id as u32;
        let _ = state.hot_world.set_position(pid, 100.0, 100.0, 0.0);
        if let Some(s) = state.sessions.get_mut(&1) {
            s.pending_appear = None;
            s.teleport_pending_until_ms = 0;
            if let Some(a) = s.actor.as_mut() {
                a.seated = true;
                a.head = 1234;
            }
        }
        let mut out = Vec::new();
        runtime.on_stop_move(&mut state, 1, 250, 100, 0, 9999, &mut out);
        let snap = state.hot_world.get_entity(pid).unwrap();
        assert_eq!((snap.x as i32, snap.y as i32), (100, 100), "seated StopMove must not relocate player");
        assert_eq!(state.sessions[&1].actor.as_ref().unwrap().head, 1234);

        // Standing player cannot StopMove inside Talking Island center obelisk virtual obstacle.
        if let Some(a) = state.sessions.get_mut(&1).unwrap().actor.as_mut() {
            a.seated = false;
        }
        let _ = state.hot_world.set_position(pid, -84_600.0, 243_000.0, -3_720.0);
        out.clear();
        runtime.on_stop_move(&mut state, 1, -84_214, 243_002, -3_720, 5555, &mut out);
        let snap = state.hot_world.get_entity(pid).unwrap();
        assert_eq!((snap.x as i32, snap.y as i32), (-84_600, 243_000), "StopMove into virtual obstacle must be rejected");
        assert_eq!(state.sessions[&1].actor.as_ref().unwrap().head, 1234);
    }

    #[test]
    fn on_validate_position_updates_last_committed_pos_and_echoes_current_head_on_snapback() {
        let (_tmp, runtime) = super::super::clan::tests::setup_clan_runtime("validate_commit_head");
        let mut state = runtime.state.lock().unwrap();
        let char_id = super::super::clan::tests::spawn_clan_player(
            &runtime,
            &mut state,
            1,
            "headless-val-1",
            "HeadlessVal1",
            20,
        );
        let pid = char_id as u32;
        let _ = state.hot_world.set_position(pid, 100.0, 100.0, 0.0);
        state.last_committed_pos.insert(char_id, (0, 0, 0));
        if let Some(s) = state.sessions.get_mut(&1) {
            s.pending_appear = None;
            s.teleport_pending_until_ms = 0;
            s.falling_until_ms = 0;
            if let Some(a) = s.actor.as_mut() {
                a.head = 4321;
            }
        }
        let mut out = Vec::new();
        // Within tolerance far from last_committed_pos: updates last_committed_pos in state.
        runtime.on_validate_position(&mut state, 1, 300, 100, 0, 7777, 0, &mut out);
        assert_eq!(state.last_committed_pos.get(&char_id).copied(), Some((300, 100, 0)));

        // Out-of-tolerance snapback echoes authoritative current_head (7777), not spoofed client head (9999).
        out.clear();
        runtime.on_validate_position(&mut state, 1, 5_000, 5_000, 0, 9999, 0, &mut out);
        let body = out
            .iter()
            .find_map(|cmd| match cmd {
                OutboundCmd::Send(1, frame) => unframe_body(frame).ok().filter(|b| b.first() == Some(&0x61)),
                _ => None,
            })
            .expect("expected ValidateLocation (0x61) snapback");
        let mut r = l2_c4_protocol::wire::PacketReader::new(&body);
        assert_eq!(r.opcode(), Some(0x61));
        let _oid = r.read_d().unwrap();
        let rx = r.read_d().unwrap();
        let ry = r.read_d().unwrap();
        let _rz = r.read_d().unwrap();
        let rhead = r.read_d().unwrap();
        assert_eq!((rx, ry), (300, 100));
        assert_eq!(rhead, 7777, "snapback must echo authoritative head, not client head");
    }

    /// Builds a minimal `.l2g2` region with `BVH` (`0x0002`), walkable `RNM1`
    /// (`0x0003`), and `RWV1` (`0x0004`) sections in raw UE2 coordinates.
    fn build_test_l2g2_rwv1_region(
        rx: u8,
        ry: u8,
        origin_z: i32,
        quads: &[(f32, f32, f32, f32, f32)],
        water_min_raw_z: f32,
        water_max_raw_z: f32,
    ) -> Arc<super::geodata::L2g2Region> {
        let crc32 = |bytes: &[u8]| -> u32 {
            let mut crc = !0u32;
            for &b in bytes {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    crc = if (crc & 1) != 0 {
                        (crc >> 1) ^ 0xEDB8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        };
        let wx = (i32::from(rx) - 20) * 32_768;
        let wy = (i32::from(ry) - 18) * 32_768;
        let wx_f = wx as f32;
        let wy_f = wy as f32;
        let mut tris: Vec<[[f32; 3]; 3]> = Vec::with_capacity(quads.len() * 2);
        let mut min_b = [f32::INFINITY; 3];
        let mut max_b = [f32::NEG_INFINITY; 3];
        for &(x0, y0, x1, y1, z) in quads {
            let p0 = [x0, y0, z];
            let p1 = [x1, y0, z];
            let p2 = [x1, y1, z];
            let p3 = [x0, y1, z];
            for p in [p0, p1, p2, p3] {
                for a in 0..3 {
                    min_b[a] = min_b[a].min(p[a]);
                    max_b[a] = max_b[a].max(p[a]);
                }
            }
            tris.push([p0, p1, p2]);
            tris.push([p0, p2, p3]);
        }

        let mut bvh = Vec::new();
        bvh.extend_from_slice(&((tris.len() * 3) as u32).to_le_bytes());
        bvh.extend_from_slice(&(tris.len() as u32).to_le_bytes());
        bvh.extend_from_slice(&1u32.to_le_bytes());
        bvh.extend_from_slice(&(0x02u32 | 0x04u32).to_le_bytes());
        for c in min_b {
            bvh.extend_from_slice(&c.to_le_bytes());
        }
        for c in max_b {
            bvh.extend_from_slice(&c.to_le_bytes());
        }
        bvh.extend_from_slice(&0.0f32.to_le_bytes());
        bvh.extend_from_slice(&0u32.to_le_bytes());
        for tri in &tris {
            for p in tri {
                for c in p {
                    bvh.extend_from_slice(&c.to_le_bytes());
                }
            }
        }
        for i in 0..(tris.len() * 3) as u32 {
            bvh.extend_from_slice(&i.to_le_bytes());
        }
        for c in min_b {
            bvh.extend_from_slice(&c.to_le_bytes());
        }
        for c in max_b {
            bvh.extend_from_slice(&c.to_le_bytes());
        }
        bvh.extend_from_slice(&0u32.to_le_bytes());
        bvh.extend_from_slice(&(tris.len() as u32).to_le_bytes());

        let n_quads = quads.len() as u32;
        let mut nm = Vec::new();
        nm.extend_from_slice(b"RNM1");
        nm.extend_from_slice(&[1, rx, ry, 16, 2, 0]);
        nm.extend_from_slice(&20u16.to_le_bytes());
        nm.extend_from_slice(&46u16.to_le_bytes());
        nm.extend_from_slice(&1u16.to_le_bytes());
        nm.extend_from_slice(&(n_quads * 4).to_le_bytes());
        nm.extend_from_slice(&n_quads.to_le_bytes());
        nm.extend_from_slice(&(n_quads * 4).to_le_bytes());
        nm.extend_from_slice(&0u32.to_le_bytes());
        nm.extend_from_slice(&n_quads.to_le_bytes());
        nm.extend_from_slice(&1u32.to_le_bytes());
        nm.extend_from_slice(&1u32.to_le_bytes());
        nm.extend_from_slice(&0u32.to_le_bytes());
        nm.extend_from_slice(&1u32.to_le_bytes());
        for &(x0, y0, x1, y1, z) in quads {
            let zq = z.round() as i16;
            for (px, py) in [(x0, y0), (x1, y0), (x1, y1), (x0, y1)] {
                let xc = ((px - wx_f) / 16.0).round() as u16;
                let yc = ((py - wy_f) / 16.0).round() as u16;
                nm.extend_from_slice(&xc.to_le_bytes());
                nm.extend_from_slice(&yc.to_le_bytes());
                nm.extend_from_slice(&zq.to_le_bytes());
            }
        }
        for i in 0..=n_quads {
            nm.extend_from_slice(&(i * 4).to_le_bytes());
        }
        for i in 0..(n_quads * 4) {
            nm.extend_from_slice(&i.to_le_bytes());
        }
        for _ in 0..(n_quads * 4) {
            nm.extend_from_slice(&u32::MAX.to_le_bytes());
        }
        for _ in 0..n_quads {
            nm.extend_from_slice(&[0u8, 0, 0, 0]);
        }
        nm.extend_from_slice(&0u32.to_le_bytes());
        nm.extend_from_slice(&n_quads.to_le_bytes());
        for i in 0..n_quads {
            nm.extend_from_slice(&i.to_le_bytes());
        }

        let mut rwv1 = Vec::new();
        rwv1.extend_from_slice(b"RWV1");
        rwv1.extend_from_slice(&[1u8, rx, ry, 0]);
        rwv1.extend_from_slice(&1u32.to_le_bytes());
        rwv1.extend_from_slice(&0u32.to_le_bytes());
        for v in [
            wx_f,
            wy_f,
            water_min_raw_z,
            wx_f + 32_768.0,
            wy_f + 32_768.0,
            water_max_raw_z,
        ] {
            rwv1.extend_from_slice(&v.to_le_bytes());
        }
        rwv1.extend_from_slice(&[0u8, 0, 0, 0]);
        rwv1.extend_from_slice(&water_max_raw_z.to_le_bytes());
        rwv1.extend_from_slice(&0.0f32.to_le_bytes());
        rwv1.extend_from_slice(&0.0f32.to_le_bytes());
        rwv1.extend_from_slice(&4u32.to_le_bytes());
        for [px, py] in [
            [wx_f, wy_f],
            [wx_f + 32_768.0, wy_f],
            [wx_f + 32_768.0, wy_f + 32_768.0],
            [wx_f, wy_f + 32_768.0],
        ] {
            rwv1.extend_from_slice(&px.to_le_bytes());
            rwv1.extend_from_slice(&py.to_le_bytes());
        }

        let sections = [
            (0x0002u16, 1u16, bvh),
            (0x0003u16, 1u16, nm),
            (0x0004u16, 0u16, rwv1),
        ];
        let dir_end = 64 + sections.len() * 24;
        let mut cursor = dir_end;
        let mut entries = Vec::new();
        for (kind, flags, payload) in &sections {
            let off = (cursor + 7) & !7;
            entries.push((*kind, *flags, crc32(payload), off as u64, payload.len() as u32));
            cursor = off + payload.len();
        }
        let mut out = vec![0u8; cursor];
        for (e, (_, _, payload)) in entries.iter().zip(sections.iter()) {
            let s = e.3 as usize;
            out[s..s + payload.len()].copy_from_slice(payload);
        }
        let payload_crc = crc32(&out[dir_end..]);
        for (i, e) in entries.iter().enumerate() {
            let p = 64 + i * 24;
            out[p..p + 2].copy_from_slice(&e.0.to_le_bytes());
            out[p + 2..p + 4].copy_from_slice(&e.1.to_le_bytes());
            out[p + 4..p + 8].copy_from_slice(&e.2.to_le_bytes());
            out[p + 8..p + 16].copy_from_slice(&e.3.to_le_bytes());
            out[p + 16..p + 20].copy_from_slice(&e.4.to_le_bytes());
            out[p + 20..p + 24].copy_from_slice(&e.4.to_le_bytes());
        }
        out[0..4].copy_from_slice(b"L2G2");
        out[4..6].copy_from_slice(&1u16.to_le_bytes());
        out[10] = rx;
        out[11] = ry;
        out[14] = 16;
        out[15] = 2;
        out[16..18].copy_from_slice(&4500u16.to_le_bytes());
        out[18..20].copy_from_slice(&46u16.to_le_bytes());
        out[20..22].copy_from_slice(&(entries.len() as u16).to_le_bytes());
        out[28..32].copy_from_slice(&payload_crc.to_le_bytes());
        let total_len = out.len() as u64;
        out[32..40].copy_from_slice(&total_len.to_le_bytes());
        out[40..44].copy_from_slice(&wx.to_le_bytes());
        out[44..48].copy_from_slice(&wy.to_le_bytes());
        out[48..52].copy_from_slice(&origin_z.to_le_bytes());
        out[52..56].copy_from_slice(&1u32.to_le_bytes());
        let hcrc = crc32(&out[0..64]);
        out[24..28].copy_from_slice(&hcrc.to_le_bytes());
        Arc::new(super::geodata::L2g2Region::from_bytes(&out).expect("decode synthetic rwv1 l2g2"))
    }

    fn setup_magic_shop_l2g2_runtime(
        label: &str,
    ) -> (
        super::super::clan::tests::ClanTestDir,
        GameRuntime,
        i64,
    ) {
        let (tmp, base_rt) = super::super::clan::tests::setup_clan_runtime(label);
        // Inject an unshifted raw c4_water_zones box extending up to -3750 so tests
        // prove RWV1 takes exclusive precedence and dry ground never turns wet.
        let data_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let mut wd = LoadedWorldData::load_from_dir(&data_dir).expect("load data");
        wd.water_zones.push(l2_world_data::zones::WaterZone {
            id: 99_001,
            shape: l2_world_data::zones::WaterZoneShape::Cuboid,
            min_x: -98_304,
            max_x: -65_536,
            min_y: 229_376,
            max_y: 262_144,
            min_z: -4_780,
            max_z: -3_750,
        });
        let world_data = Arc::new(wd);
        let mut state = base_rt.state.into_inner().unwrap();
        state.geodata = geodata::NativeGeodata::new_with_format(
            std::path::PathBuf::new(),
            geodata::GeodataFormat::L2g2,
        );
        // Region (17, 25): RWV1 sea level raw -3779.9931640625 -> server -3753.9931640625.
        let region = build_test_l2g2_rwv1_region(
            17,
            25,
            -4_682,
            &[
                // Magic Shop courtyard (-84600, 240937): raw -3755.8 -> server -3729.8 (round -3730).
                (-84_992.0, 240_512.0, -84_096.0, 241_408.0, -3_755.8),
                // (-82575, 239056) dry platform: raw -3746.0 -> server -3720.0.
                (-83_072.0, 238_592.0, -82_048.0, 239_616.0, -3_746.0),
                // Upper bridge directly above Magic Shop: raw -3026.0 -> server -3000.0.
                (-84_992.0, 240_512.0, -84_096.0, 241_408.0, -3_026.0),
                // Dry beach west of Magic Shop (+14u above sea): raw -3766.0 -> server -3740.0.
                (-85_504.0, 240_512.0, -84_992.0, 241_408.0, -3_766.0),
                // Deep ocean seabed: raw -4682.0 -> server -4656.0.
                (-86_528.0, 240_512.0, -85_504.0, 241_408.0, -4_682.0),
            ],
            -4_779.993_164_062_5,
            -3_779.993_164_062_5,
        );
        state.geodata.register_test_l2g2_region(17, 25, region);
        let runtime = GameRuntime {
            opts: base_rt.opts,
            world_data,
            store: base_rt.store,
            admissions: base_rt.admissions,
            state: Mutex::new(state),
            tcp: base_rt.tcp,
            tick_stop: base_rt.tick_stop,
            perf: base_rt.perf,
        };
        let char_id = {
            let mut st = runtime.state.lock().unwrap();
            let cid = super::super::clan::tests::spawn_clan_player(
                &runtime,
                &mut st,
                1,
                "headless-magic-shop",
                "MagicShopHero",
                20,
            );
            if let Some(s) = st.sessions.get_mut(&1) {
                s.pending_appear = None;
                s.teleport_pending_until_ms = 0;
                s.falling_until_ms = 0;
            }
            cid
        };
        (tmp, runtime, char_id)
    }

    fn setup_gauges_in(cmds: &[OutboundCmd], conn_id: u64) -> Vec<(i32, i32, i32)> {
        cmds.iter()
            .filter_map(|cmd| {
                let OutboundCmd::Send(cid, frame) = cmd else {
                    return None;
                };
                if *cid != conn_id {
                    return None;
                }
                let body = unframe_body(frame).ok()?;
                let mut r = l2_c4_protocol::wire::PacketReader::new(&body);
                if r.opcode()? != 0x6d {
                    return None;
                }
                Some((r.read_d().ok()?, r.read_d().ok()?, r.read_d().ok()?))
            })
            .collect()
    }

    fn packet_pos_xyz(cmds: &[OutboundCmd], conn_id: u64, opcode: u8) -> Option<(i32, i32, i32)> {
        cmds.iter().find_map(|cmd| {
            let OutboundCmd::Send(cid, frame) = cmd else {
                return None;
            };
            if *cid != conn_id {
                return None;
            }
            let body = unframe_body(frame).ok()?;
            let mut r = l2_c4_protocol::wire::PacketReader::new(&body);
            if r.opcode()? != opcode {
                return None;
            }
            let _oid = r.read_d().ok()?;
            Some((r.read_d().ok()?, r.read_d().ok()?, r.read_d().ok()?))
        })
    }

    #[test]
    fn magic_shop_raw_client_z_stays_dry_and_snaps_to_walkable_floor() {
        let (_tmp, runtime, char_id) = setup_magic_shop_l2g2_runtime("magic_shop_raw_z");
        let pid = char_id as u32;
        let mut state = runtime.state.lock().unwrap();
        let (run_spd, swim_spd) = {
            let a = state.sessions[&1].actor.as_ref().unwrap();
            (a.run_speed, a.swim_speed)
        };
        assert_ne!(run_spd, swim_spd, "positive control requires distinct run/swim speeds");

        // 1. Magic Shop courtyard (-84600, 240937), floor ~-3729.8 (-3730) vs sea -3753.993,
        //    with unshifted raw client click dst_z=-3755: stays dry, no clamp to -3754, run speed.
        let _ = state.hot_world.set_position(pid, -84_500.0, 240_937.0, -3_730.0);
        let mut out = Vec::new();
        assert!(start_player_move_to(
            &mut state,
            1,
            -84_600,
            240_937,
            -3_755,
            &runtime.world_data.water_zones,
            &mut out,
        ));
        assert_eq!(first_move_dest(&out), Some((-84_600, 240_937, -3_730)));
        assert_eq!(state.hot_world.get_entity(pid).unwrap().move_speed, run_spd as f32);

        // sync_water_state with raw -3755 on Magic Shop stays dry with no SetupGauge (0x6d).
        out.clear();
        sync_water_state(
            &runtime.world_data,
            &mut state,
            1,
            -84_600,
            240_937,
            -3_755,
            1_000,
            &mut out,
        );
        assert!(!state.sessions[&1].in_water);
        assert!(setup_gauges_in(&out, 1).is_empty());

        // 2. (-82575, 239056), floor -3720 vs sea -3753.993, raw click dst_z=-3746 (+8u in band,
        //    26u below floor): stays dry, dest Z snapped to -3720, run speed, no SetupGauge.
        let _ = state.hot_world.set_position(pid, -82_475.0, 239_056.0, -3_720.0);
        out.clear();
        assert!(start_player_move_to(
            &mut state,
            1,
            -82_575,
            239_056,
            -3_746,
            &runtime.world_data.water_zones,
            &mut out,
        ));
        assert_eq!(first_move_dest(&out), Some((-82_575, 239_056, -3_720)));
        assert_eq!(state.hot_world.get_entity(pid).unwrap().move_speed, run_spd as f32);
        out.clear();
        sync_water_state(
            &runtime.world_data,
            &mut state,
            1,
            -82_575,
            239_056,
            -3_746,
            1_100,
            &mut out,
        );
        assert!(!state.sessions[&1].in_water);
        assert!(setup_gauges_in(&out, 1).is_empty());

        // 3. StopMove and ValidatePosition with raw -3755 / -3746 snap to walkable floor_z (-3730 / -3720),
        //    stay dry, and never emit a breath gauge (0x6d).
        let _ = state.hot_world.set_position(pid, -84_500.0, 240_937.0, -3_730.0);
        out.clear();
        runtime.on_stop_move(&mut state, 1, -84_600, 240_937, -3_755, 100, &mut out);
        assert_eq!(packet_pos_xyz(&out, 1, 0x47), Some((-84_600, 240_937, -3_730)));
        assert_eq!(state.hot_world.get_entity(pid).unwrap().z, -3_730.0);
        assert!(!state.sessions[&1].in_water);
        assert!(setup_gauges_in(&out, 1).is_empty());

        out.clear();
        runtime.on_validate_position(&mut state, 1, -84_600, 240_937, -3_755, 100, 0, &mut out);
        assert_eq!(packet_pos_xyz(&out, 1, 0x61), Some((-84_600, 240_937, -3_730)));
        assert_eq!(state.hot_world.get_entity(pid).unwrap().z, -3_730.0);
        assert!(!state.sessions[&1].in_water);
        assert!(setup_gauges_in(&out, 1).is_empty());

        // Exiting stale submerged state onto Magic Shop courtyard with raw -3755 clears gauge & snaps to -3730.
        {
            let s = state.sessions.get_mut(&1).unwrap();
            s.in_water = true;
            s.liquid_status = l2_geodata_core::LiquidStatus::Submerged;
        }
        out.clear();
        runtime.on_validate_position(&mut state, 1, -84_600, 240_937, -3_755, 100, 0, &mut out);
        assert_eq!(packet_pos_xyz(&out, 1, 0x61), Some((-84_600, 240_937, -3_730)));
        assert!(!state.sessions[&1].in_water);
        assert_eq!(state.sessions[&1].liquid_status, l2_geodata_core::LiquidStatus::Dry);
        assert_eq!(setup_gauges_in(&out, 1), vec![(2, 0, 0)]);

        let _ = state.hot_world.set_position(pid, -82_475.0, 239_056.0, -3_720.0);
        out.clear();
        runtime.on_stop_move(&mut state, 1, -82_575, 239_056, -3_746, 200, &mut out);
        assert_eq!(packet_pos_xyz(&out, 1, 0x47), Some((-82_575, 239_056, -3_720)));
        assert!(!state.sessions[&1].in_water);
        assert!(setup_gauges_in(&out, 1).is_empty());

        out.clear();
        runtime.on_validate_position(&mut state, 1, -82_575, 239_056, -3_746, 200, 0, &mut out);
        assert_eq!(packet_pos_xyz(&out, 1, 0x61), Some((-82_575, 239_056, -3_720)));
        assert!(!state.sessions[&1].in_water);
        assert!(setup_gauges_in(&out, 1).is_empty());

        // 4. Multi-floor safety: upper bridge at server -3000 with raw -3026 snaps to -3000
        //    (never down to courtyard -3730), and falling at -3400 stays -3400 (never snaps down).
        let _ = state.hot_world.set_position(pid, -84_600.0, 240_937.0, -3_000.0);
        out.clear();
        runtime.on_validate_position(&mut state, 1, -84_600, 240_937, -3_026, 300, 0, &mut out);
        assert_eq!(packet_pos_xyz(&out, 1, 0x61), Some((-84_600, 240_937, -3_000)));
        assert_eq!(state.hot_world.get_entity(pid).unwrap().z, -3_000.0);

        out.clear();
        runtime.on_validate_position(&mut state, 1, -84_600, 240_937, -3_400, 300, 0, &mut out);
        assert_eq!(packet_pos_xyz(&out, 1, 0x61), Some((-84_600, 240_937, -3_400)));

        // Within 512u tolerance below the upper bridge (cur_z = -3130, floor_z = -3000),
        // client claiming raw -3026 does NOT snap upward >100u onto the upper bridge.
        let _ = state.hot_world.set_position(pid, -84_600.0, 240_937.0, -3_130.0);
        out.clear();
        runtime.on_stop_move(&mut state, 1, -84_600, 240_937, -3_026, 300, &mut out);
        assert_eq!(packet_pos_xyz(&out, 1, 0x47), Some((-84_600, 240_937, -3_026)));

        // Out-of-tolerance (>512u) jump from courtyard (-3730) to upper bridge (-3026) stays at -3730.
        let _ = state.hot_world.set_position(pid, -84_600.0, 240_937.0, -3_730.0);
        out.clear();
        runtime.on_stop_move(&mut state, 1, -84_600, 240_937, -3_026, 300, &mut out);
        assert_eq!(packet_pos_xyz(&out, 1, 0x47), Some((-84_600, 240_937, -3_730)));
    }

    #[test]
    fn deep_rwv1_water_keeps_swim_clamp_and_breath_gauge() {
        let (_tmp, runtime, char_id) = setup_magic_shop_l2g2_runtime("deep_rwv1_swim");
        let pid = char_id as u32;
        let mut state = runtime.state.lock().unwrap();
        let swim_spd = state.sessions[&1].actor.as_ref().unwrap().swim_speed;

        // Genuine deep ocean (-86000, 240937): seabed -4656, RWV1 sea -3753.993.
        let _ = state.hot_world.set_position(pid, -85_800.0, 240_937.0, -3_754.0);
        state.sessions.get_mut(&1).unwrap().in_water = false;
        let mut out = Vec::new();
        assert!(start_player_move_to(
            &mut state,
            1,
            -86_000,
            240_937,
            -3_754,
            &runtime.world_data.water_zones,
            &mut out,
        ));
        assert_eq!(first_move_dest(&out), Some((-86_000, 240_937, -3_754)));
        assert_eq!(state.hot_world.get_entity(pid).unwrap().move_speed, swim_spd as f32);

        // Surface swimming keeps in_water=true (swim speed) with NO breath bar (eyes above surface).
        out.clear();
        sync_water_state(
            &runtime.world_data,
            &mut state,
            1,
            -86_000,
            240_937,
            -3_754,
            1_000,
            &mut out,
        );
        assert!(state.sessions[&1].in_water);
        assert_eq!(
            state.sessions[&1].liquid_status,
            l2_geodata_core::LiquidStatus::SurfaceSwim
        );
        assert!(setup_gauges_in(&out, 1).is_empty());

        // Diving deep (-4200, eyes below -3753.993) enters Submerged and emits SetupGauge (0x6d, color=2, 60000ms).
        out.clear();
        runtime.on_validate_position(&mut state, 1, -86_000, 240_937, -4_200, 0, 0, &mut out);
        assert_eq!(packet_pos_xyz(&out, 1, 0x61), Some((-86_000, 240_937, -4_200)));
        assert!(state.sessions[&1].in_water);
        assert_eq!(
            state.sessions[&1].liquid_status,
            l2_geodata_core::LiquidStatus::Submerged
        );
        assert_eq!(setup_gauges_in(&out, 1), vec![(2, 60_000, 60_000)]);

        // Surfacing back to -3754 dismisses breath gauge while keeping SurfaceSwim (in_water=true).
        out.clear();
        sync_water_state(
            &runtime.world_data,
            &mut state,
            1,
            -86_000,
            240_937,
            -3_754,
            1_500,
            &mut out,
        );
        assert!(state.sessions[&1].in_water);
        assert_eq!(
            state.sessions[&1].liquid_status,
            l2_geodata_core::LiquidStatus::SurfaceSwim
        );
        assert_eq!(setup_gauges_in(&out, 1), vec![(2, 0, 0)]);

        // Dry beach (+14u above sea at -3740) -> deep ocean enters water at swim_speed.
        {
            let s = state.sessions.get_mut(&1).unwrap();
            s.in_water = false;
            s.liquid_status = l2_geodata_core::LiquidStatus::Dry;
        }
        let _ = state.hot_world.set_position(pid, -85_250.0, 240_937.0, -3_740.0);
        out.clear();
        assert!(start_player_move_to(
            &mut state,
            1,
            -86_000,
            240_937,
            -3_754,
            &runtime.world_data.water_zones,
            &mut out,
        ));
        assert_eq!(first_move_dest(&out), Some((-86_000, 240_937, -3_754)));
        assert_eq!(state.hot_world.get_entity(pid).unwrap().move_speed, swim_spd as f32);
    }

    fn build_test_l2g2_wyvern_region(
        rx: u8,
        ry: u8,
        tris: &[[[f32; 3]; 3]],
        water_min_raw_z: f32,
        water_max_raw_z: f32,
    ) -> Arc<super::geodata::L2g2Region> {
        let crc32 = |bytes: &[u8]| -> u32 {
            let mut crc = !0u32;
            for &b in bytes {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    crc = if (crc & 1) != 0 {
                        (crc >> 1) ^ 0xEDB8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        };
        let wx = (i32::from(rx) - 20) * 32_768;
        let wy = (i32::from(ry) - 18) * 32_768;
        let wx_f = wx as f32;
        let wy_f = wy as f32;
        let mut min_b = [f32::INFINITY; 3];
        let mut max_b = [f32::NEG_INFINITY; 3];
        for tri in tris {
            for p in tri {
                for a in 0..3 {
                    min_b[a] = min_b[a].min(p[a]);
                    max_b[a] = max_b[a].max(p[a]);
                }
            }
        }
        let mut bvh = Vec::new();
        bvh.extend_from_slice(&((tris.len() * 3) as u32).to_le_bytes());
        bvh.extend_from_slice(&(tris.len() as u32).to_le_bytes());
        bvh.extend_from_slice(&1u32.to_le_bytes());
        bvh.extend_from_slice(&(0x02u32 | 0x04u32).to_le_bytes());
        for c in min_b {
            bvh.extend_from_slice(&c.to_le_bytes());
        }
        for c in max_b {
            bvh.extend_from_slice(&c.to_le_bytes());
        }
        bvh.extend_from_slice(&0.0f32.to_le_bytes());
        bvh.extend_from_slice(&0u32.to_le_bytes());
        for tri in tris {
            for p in tri {
                for c in p {
                    bvh.extend_from_slice(&c.to_le_bytes());
                }
            }
        }
        for i in 0..(tris.len() * 3) as u32 {
            bvh.extend_from_slice(&i.to_le_bytes());
        }
        for c in min_b {
            bvh.extend_from_slice(&c.to_le_bytes());
        }
        for c in max_b {
            bvh.extend_from_slice(&c.to_le_bytes());
        }
        bvh.extend_from_slice(&0u32.to_le_bytes());
        bvh.extend_from_slice(&(tris.len() as u32).to_le_bytes());

        let mut rwv1 = Vec::new();
        rwv1.extend_from_slice(b"RWV1");
        rwv1.extend_from_slice(&[1u8, rx, ry, 0]);
        rwv1.extend_from_slice(&1u32.to_le_bytes());
        rwv1.extend_from_slice(&0u32.to_le_bytes());
        for v in [
            wx_f,
            wy_f,
            water_min_raw_z,
            wx_f + 32_768.0,
            wy_f + 32_768.0,
            water_max_raw_z,
        ] {
            rwv1.extend_from_slice(&v.to_le_bytes());
        }
        rwv1.extend_from_slice(&[0u8, 0, 0, 0]);
        rwv1.extend_from_slice(&water_max_raw_z.to_le_bytes());
        rwv1.extend_from_slice(&0.0f32.to_le_bytes());
        rwv1.extend_from_slice(&0.0f32.to_le_bytes());
        rwv1.extend_from_slice(&4u32.to_le_bytes());
        for [px, py] in [
            [wx_f, wy_f],
            [wx_f + 32_768.0, wy_f],
            [wx_f + 32_768.0, wy_f + 32_768.0],
            [wx_f, wy_f + 32_768.0],
        ] {
            rwv1.extend_from_slice(&px.to_le_bytes());
            rwv1.extend_from_slice(&py.to_le_bytes());
        }

        let sections = [(0x0002u16, 1u16, bvh), (0x0004u16, 0u16, rwv1)];
        let dir_end = 64 + sections.len() * 24;
        let mut cursor = dir_end;
        let mut entries = Vec::new();
        for (kind, flags, payload) in &sections {
            let off = (cursor + 7) & !7;
            entries.push((*kind, *flags, crc32(payload), off as u64, payload.len() as u32));
            cursor = off + payload.len();
        }
        let mut out = vec![0u8; cursor];
        for (e, (_, _, payload)) in entries.iter().zip(sections.iter()) {
            let s = e.3 as usize;
            out[s..s + payload.len()].copy_from_slice(payload);
        }
        let payload_crc = crc32(&out[dir_end..]);
        for (i, e) in entries.iter().enumerate() {
            let p = 64 + i * 24;
            out[p..p + 2].copy_from_slice(&e.0.to_le_bytes());
            out[p + 2..p + 4].copy_from_slice(&e.1.to_le_bytes());
            out[p + 4..p + 8].copy_from_slice(&e.2.to_le_bytes());
            out[p + 8..p + 16].copy_from_slice(&e.3.to_le_bytes());
            out[p + 16..p + 20].copy_from_slice(&e.4.to_le_bytes());
            out[p + 20..p + 24].copy_from_slice(&e.4.to_le_bytes());
        }
        out[0..4].copy_from_slice(b"L2G2");
        out[4..6].copy_from_slice(&1u16.to_le_bytes());
        out[10] = rx;
        out[11] = ry;
        out[14] = 16;
        out[15] = 2;
        out[16..18].copy_from_slice(&4500u16.to_le_bytes());
        out[18..20].copy_from_slice(&46u16.to_le_bytes());
        out[20..22].copy_from_slice(&(entries.len() as u16).to_le_bytes());
        out[28..32].copy_from_slice(&payload_crc.to_le_bytes());
        let total_len = out.len() as u64;
        out[32..40].copy_from_slice(&total_len.to_le_bytes());
        out[40..44].copy_from_slice(&wx.to_le_bytes());
        out[44..48].copy_from_slice(&wy.to_le_bytes());
        out[48..52].copy_from_slice(&(-4_682i32).to_le_bytes());
        out[52..56].copy_from_slice(&1u32.to_le_bytes());
        let hcrc = crc32(&out[0..64]);
        out[24..28].copy_from_slice(&hcrc.to_le_bytes());
        Arc::new(super::geodata::L2g2Region::from_bytes(&out).expect("decode wyvern test l2g2"))
    }

    #[test]
    fn liquid_status_wading_hysteresis_and_eyes_vs_feet() {
        let (_tmp, runtime, char_id) = setup_magic_shop_l2g2_runtime("liquid_wading_hyst");
        let pid = char_id as u32;
        let mut state = runtime.state.lock().unwrap();
        let (run_spd, swim_spd) = {
            let a = state.sessions[&1].actor.as_ref().unwrap();
            (a.run_speed, a.swim_speed)
        };
        // Region (17, 25): RWV1 sea raw -3780 -> server -3754.
        // Quads with exact depths: 48u (-3802), 49u (-3803), 45u (-3799), 41u (-3795), 902u (-4656).
        let region = build_test_l2g2_rwv1_region(
            17,
            25,
            -4_682,
            &[
                (-85_000.0, 240_000.0, -84_800.0, 240_200.0, -3_828.0), // server -3802, depth 48
                (-84_800.0, 240_000.0, -84_600.0, 240_200.0, -3_829.0), // server -3803, depth 49
                (-84_600.0, 240_000.0, -84_400.0, 240_200.0, -3_825.0), // server -3799, depth 45
                (-84_400.0, 240_000.0, -84_200.0, 240_200.0, -3_821.0), // server -3795, depth 41
                (-86_000.0, 240_000.0, -85_500.0, 240_500.0, -4_682.0), // server -4656, depth 902
            ],
            -4_780.0,
            -3_780.0,
        );
        state.geodata.register_test_l2g2_region(17, 25, region);
        let eye_h = {
            let sz = state.sessions[&1].actor.as_ref().unwrap().size;
            l2_geodata_core::head_height_for_size(sz)
        };
        assert!((36.0..=56.0).contains(&eye_h));

        // 1. Depth 48.0 stays Wading (dry-footed: run_speed, !in_water, no breath bar).
        let _ = state.hot_world.set_position(pid, -84_950.0, 240_100.0, -3_802.0);
        let mut out = Vec::new();
        sync_water_state(&runtime.world_data, &mut state, 1, -84_900, 240_100, -3_802, 1_000, &mut out);
        assert_eq!(state.sessions[&1].liquid_status, l2_geodata_core::LiquidStatus::Wading);
        assert!(!state.sessions[&1].in_water);
        assert!(setup_gauges_in(&out, 1).is_empty());
        out.clear();
        assert!(start_player_move_to(
            &mut state,
            1,
            -84_850,
            240_100,
            -3_802,
            &runtime.world_data.water_zones,
            &mut out,
        ));
        assert_eq!(state.hot_world.get_entity(pid).unwrap().move_speed, run_spd as f32);

        // 2. Hysteresis (48.0 > 42.0):
        //    - At the surface (feet=-3754, eyes above water): 49 enters SurfaceSwim, 45 stays, 41 exits to Wading.
        out.clear();
        sync_water_state(&runtime.world_data, &mut state, 1, -84_700, 240_100, -3_754, 1_100, &mut out);
        assert_eq!(state.sessions[&1].liquid_status, l2_geodata_core::LiquidStatus::SurfaceSwim);
        assert!(state.sessions[&1].in_water);
        assert!(setup_gauges_in(&out, 1).is_empty());

        out.clear();
        sync_water_state(&runtime.world_data, &mut state, 1, -84_500, 240_100, -3_754, 1_200, &mut out);
        assert_eq!(
            state.sessions[&1].liquid_status,
            l2_geodata_core::LiquidStatus::SurfaceSwim,
            "depth 45u must remain swimming under 42u exit hysteresis"
        );
        assert!(state.sessions[&1].in_water);
        assert!(setup_gauges_in(&out, 1).is_empty());

        out.clear();
        sync_water_state(&runtime.world_data, &mut state, 1, -84_300, 240_100, -3_754, 1_300, &mut out);
        assert_eq!(
            state.sessions[&1].liquid_status,
            l2_geodata_core::LiquidStatus::Wading,
            "depth 41u must exit swim back to wading"
        );
        assert!(!state.sessions[&1].in_water);
        assert!(setup_gauges_in(&out, 1).is_empty());

        //    - With feet on the bed (-3803, eye_h < 49u -> eyes below surface): 49 enters Submerged with breath bar,
        //      45 stays Submerged, 41 exits to Wading and dismisses breath bar.
        out.clear();
        sync_water_state(&runtime.world_data, &mut state, 1, -84_700, 240_100, -3_803, 1_400, &mut out);
        assert_eq!(state.sessions[&1].liquid_status, l2_geodata_core::LiquidStatus::Submerged);
        assert!(state.sessions[&1].in_water);
        assert_eq!(setup_gauges_in(&out, 1), vec![(2, 60_000, 60_000)]);

        out.clear();
        sync_water_state(&runtime.world_data, &mut state, 1, -84_500, 240_100, -3_799, 1_500, &mut out);
        assert_eq!(state.sessions[&1].liquid_status, l2_geodata_core::LiquidStatus::Submerged);
        assert!(state.sessions[&1].in_water);
        assert!(setup_gauges_in(&out, 1).is_empty());

        out.clear();
        sync_water_state(&runtime.world_data, &mut state, 1, -84_300, 240_100, -3_795, 1_600, &mut out);
        assert_eq!(state.sessions[&1].liquid_status, l2_geodata_core::LiquidStatus::Wading);
        assert!(!state.sessions[&1].in_water);
        assert_eq!(setup_gauges_in(&out, 1), vec![(2, 0, 0)]);

        // 3. Deep water eyes-vs-feet & drowning gating (+4u exit hysteresis).
        let _ = state.hot_world.set_position(pid, -85_750.0, 240_250.0, -3_754.0);
        out.clear();
        sync_water_state(&runtime.world_data, &mut state, 1, -85_750, 240_250, -3_754, 2_000, &mut out);
        assert_eq!(state.sessions[&1].liquid_status, l2_geodata_core::LiquidStatus::SurfaceSwim);
        assert!(state.sessions[&1].in_water);
        assert!(state.sessions[&1].next_drown_tick_ms.is_none());
        assert!(setup_gauges_in(&out, 1).is_empty());
        let hp_before = state.hot_world.get_entity(pid).unwrap().hp;
        out.clear();
        tick_drowning(&runtime.world_data, &runtime.store, &mut state, 90_000, &mut out);
        assert_eq!(state.hot_world.get_entity(pid).unwrap().hp, hp_before);

        // Move eyes strictly below surface (-3754 - eye_h - 2).
        let sub_z = -3_754 - eye_h.ceil() as i32 - 2;
        let _ = state.hot_world.set_position(pid, -85_750.0, 240_250.0, sub_z as f32);
        out.clear();
        sync_water_state(&runtime.world_data, &mut state, 1, -85_750, 240_250, sub_z, 3_000, &mut out);
        assert_eq!(state.sessions[&1].liquid_status, l2_geodata_core::LiquidStatus::Submerged);
        assert_eq!(setup_gauges_in(&out, 1), vec![(2, 60_000, 60_000)]);
        let deadline = state.sessions[&1].next_drown_tick_ms.expect("drown timer set");

        // Eye hysteresis: eye_z = surface + 3 stays Submerged.
        let hyst_stay_z = -3_754 - eye_h.round() as i32 + 3;
        let _ = state
            .hot_world
            .set_position(pid, -85_750.0, 240_250.0, hyst_stay_z as f32);
        out.clear();
        sync_water_state(&runtime.world_data, &mut state, 1, -85_750, 240_250, hyst_stay_z, 3_500, &mut out);
        assert_eq!(state.sessions[&1].liquid_status, l2_geodata_core::LiquidStatus::Submerged);
        assert!(setup_gauges_in(&out, 1).is_empty());

        // Drowning ticks once past deadline while Submerged.
        out.clear();
        tick_drowning(&runtime.world_data, &runtime.store, &mut state, deadline, &mut out);
        assert!(state.hot_world.get_entity(pid).unwrap().hp < hp_before);

        // Eye rises to surface + 6 -> SurfaceSwim, gauge dismissed, in_water stays true.
        let hyst_exit_z = -3_754 - eye_h.round() as i32 + 6;
        let _ = state
            .hot_world
            .set_position(pid, -85_750.0, 240_250.0, hyst_exit_z as f32);
        out.clear();
        sync_water_state(&runtime.world_data, &mut state, 1, -85_750, 240_250, hyst_exit_z, deadline + 100, &mut out);
        assert_eq!(state.sessions[&1].liquid_status, l2_geodata_core::LiquidStatus::SurfaceSwim);
        assert!(state.sessions[&1].in_water);
        assert!(state.sessions[&1].next_drown_tick_ms.is_none());
        assert_eq!(setup_gauges_in(&out, 1), vec![(2, 0, 0)]);

        // Swimming in deep water uses swim_speed.
        out.clear();
        assert!(start_player_move_to(
            &mut state,
            1,
            -85_650,
            240_250,
            -3_754,
            &runtime.world_data.water_zones,
            &mut out,
        ));
        assert_eq!(state.hot_world.get_entity(pid).unwrap().move_speed, swim_spd as f32);
    }

    #[test]
    fn wyvern_flight_uses_slide_move_blocks_walls_ceilings_and_water_skim() {
        let (_tmp, runtime, char_id) = setup_magic_shop_l2g2_runtime("wyvern_slide_move");
        let pid = char_id as u32;
        let mut state = runtime.state.lock().unwrap();
        // Raw Z offset is -26u (raw = server - 26):
        // - Vertical wall at x = -84000, y in [240000, 242000], server z in [-3900, -3000].
        // - Low roof slab at x in [-83000, -82600], y in [240000, 240400], server z = -3500.
        // - RWV1 sea surface at raw -3780 -> server -3754.
        let tris = [
            // Vertical wall facing -X.
            [[-84_000.0, 240_000.0, -3_926.0], [-84_000.0, 242_000.0, -3_926.0], [-84_000.0, 242_000.0, -3_026.0]],
            [[-84_000.0, 240_000.0, -3_926.0], [-84_000.0, 242_000.0, -3_026.0], [-84_000.0, 240_000.0, -3_026.0]],
            // Low ceiling slab at raw -3526 (server -3500).
            [[-83_000.0, 240_000.0, -3_526.0], [-82_600.0, 240_000.0, -3_526.0], [-82_600.0, 240_400.0, -3_526.0]],
            [[-83_000.0, 240_000.0, -3_526.0], [-82_600.0, 240_400.0, -3_526.0], [-83_000.0, 240_400.0, -3_526.0]],
        ];
        let region = build_test_l2g2_wyvern_region(17, 25, &tris, -4_780.0, -3_780.0);
        state.geodata.register_test_l2g2_region(17, 25, region);
        state.sessions.get_mut(&1).unwrap().mount_npc_id = l2_siege_core::rules::WYVERN_NPC_ID;
        let has_action_failed = |cmds: &[OutboundCmd]| {
            cmds.iter().any(|cmd| {
                matches!(cmd, OutboundCmd::Send(_, frame)
                    if unframe_body(frame).ok().and_then(|b| b.first().copied()) == Some(0x25))
            })
        };

        // 1. Open-sky flight succeeds.
        let _ = state.hot_world.set_position(pid, -84_300.0, 241_000.0, -3_400.0);
        let mut out = Vec::new();
        assert!(start_player_move_to(
            &mut state,
            1,
            -84_150,
            241_000,
            -3_400,
            &runtime.world_data.water_zones,
            &mut out,
        ));
        assert_eq!(first_move_dest(&out), Some((-84_150, 241_000, -3_400)));

        // 2. Flying straight into the vertical wall clamps outside x <= -84000 - R(30).
        out.clear();
        assert!(start_player_move_to(
            &mut state,
            1,
            -83_800,
            241_000,
            -3_400,
            &runtime.world_data.water_zones,
            &mut out,
        ));
        let wall_dest = first_move_dest(&out).expect("clamped move emitted");
        assert!(
            wall_dest.0 <= -84_025,
            "wyvern must not fly through wall at x=-84000, got {wall_dest:?}"
        );

        // 3. Flying straight under low ceiling (100u below slab at -3500) is denied with ActionFailed.
        let _ = state.hot_world.set_position(pid, -83_200.0, 240_200.0, -3_600.0);
        out.clear();
        assert!(!start_player_move_to(
            &mut state,
            1,
            -82_800,
            240_200,
            -3_600,
            &runtime.world_data.water_zones,
            &mut out,
        ));
        assert!(has_action_failed(&out));

        // 4. Diving into RWV1 ocean (-3754) clamps onto water-skim plane (>= -3754 + 30 = -3724).
        let _ = state.hot_world.set_position(pid, -85_000.0, 241_000.0, -3_500.0);
        out.clear();
        assert!(start_player_move_to(
            &mut state,
            1,
            -85_200,
            241_000,
            -3_900,
            &runtime.world_data.water_zones,
            &mut out,
        ));
        let skim_dest = first_move_dest(&out).expect("water-skim move emitted");
        assert!(
            skim_dest.2 >= -3_725,
            "wyvern must skim above RWV1 sea -3754 + R(30), got {skim_dest:?}"
        );

        // 5. on_stop_move and on_validate_position refuse wall-teleport & underwater client reports.
        let _ = state.hot_world.set_position(pid, -84_100.0, 241_000.0, -3_400.0);
        out.clear();
        runtime.on_stop_move(&mut state, 1, -83_900, 241_000, -3_400, 100, &mut out);
        assert!(
            state.hot_world.get_entity(pid).unwrap().x <= -84_025.0,
            "StopMove must clamp wyvern before wall, got x={}",
            state.hot_world.get_entity(pid).unwrap().x
        );

        let _ = state.hot_world.set_position(pid, -84_100.0, 241_000.0, -3_400.0);
        out.clear();
        runtime.on_validate_position(&mut state, 1, -83_900, 241_000, -3_400, 100, 0, &mut out);
        assert!(
            state.hot_world.get_entity(pid).unwrap().x <= -84_025.0,
            "ValidatePosition must clamp wyvern before wall, got x={}",
            state.hot_world.get_entity(pid).unwrap().x
        );

        let _ = state.hot_world.set_position(pid, -85_000.0, 241_000.0, -3_650.0);
        out.clear();
        runtime.on_validate_position(&mut state, 1, -85_000, 241_000, -3_850, 100, 0, &mut out);
        assert!(
            state.hot_world.get_entity(pid).unwrap().z >= -3_725.0,
            "ValidatePosition must not let wyvern dive underwater, got z={}",
            state.hot_world.get_entity(pid).unwrap().z
        );
    }

    #[test]
    fn forward_dock_probe_steps_from_rwv1_water_onto_dry_dock() {
        let (_tmp, runtime, _char_id) = setup_magic_shop_l2g2_runtime("fwd_dock_probe");
        let mut state = runtime.state.lock().unwrap();
        // Seabed -4656 at x < -85504, dry beach/dock deck at -3740 (+14u above RWV1 sea -3754) at x >= -85504.
        let hit = state
            .geodata
            .forward_dock_probe((-85_520, 240_937, -3_754), (-85_420, 240_937, -3_740), 128.0)
            .expect("forward_dock_probe should step onto dry dock deck");
        assert!(hit.0 >= -85_504 && hit.2 == -3_740, "unexpected dock hit: {hit:?}");
    }

    #[test]
    fn shoreline_slope_raw_z_snaps_without_water_clamp_or_breath_gauge() {
        let (_tmp, base_rt) = super::super::clan::tests::setup_clan_runtime("anom4_shoreline");
        let data_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let world_data = Arc::new(LoadedWorldData::load_from_dir(&data_dir).expect("load data"));
        let mut state = base_rt.state.into_inner().unwrap();
        state.geodata = geodata::NativeGeodata::new_with_format(
            std::path::PathBuf::new(),
            geodata::GeodataFormat::L2g2,
        );
        // 16u-aligned synthetic quads matching the Talking Island shoreline slope
        // around (-83255, 238663) and (-84129, 238971) against RWV1 sea -3753.993 srv.
        let region = build_test_l2g2_rwv1_region(
            17,
            25,
            -4_682,
            &[
                // (-83255, 238663): raw -3748.0 -> srv -3722 (dz=32 from raw -3754).
                (-83_584.0, 238_464.0, -83_072.0, 238_720.0, -3_748.0),
                // Nearby upslope (-83255, 238760): raw -3747.0 -> srv -3721 (dz=33 from raw -3754).
                (-83_584.0, 238_720.0, -83_072.0, 238_976.0, -3_747.0),
                // (-84129, 238971): raw -3740.0 -> srv -3714 (dz=29 from raw -3743).
                (-84_352.0, 238_848.0, -83_840.0, 239_104.0, -3_740.0),
            ],
            -4_779.993_164_062_5,
            -3_779.993_164_062_5,
        );
        state.geodata.register_test_l2g2_region(17, 25, region);
        let runtime = GameRuntime {
            opts: base_rt.opts,
            world_data,
            store: base_rt.store,
            admissions: base_rt.admissions,
            state: Mutex::new(state),
            tcp: base_rt.tcp,
            tick_stop: base_rt.tick_stop,
            perf: base_rt.perf,
        };
        let char_id = {
            let mut st = runtime.state.lock().unwrap();
            let cid = super::super::clan::tests::spawn_clan_player(
                &runtime,
                &mut st,
                1,
                "headless-anom4",
                "ShoreHero",
                20,
            );
            if let Some(s) = st.sessions.get_mut(&1) {
                s.pending_appear = None;
                s.teleport_pending_until_ms = 0;
                s.falling_until_ms = 0;
            }
            cid
        };
        let pid = char_id as u32;
        let mut state = runtime.state.lock().unwrap();
        let mut out = Vec::new();

        // 1. (-84129, 238971, -3743): dz=29 below dry floor -3714 snaps cleanly and stays dry.
        let _ = state.hot_world.set_position(pid, -84_100.0, 238_971.0, -3_714.0);
        runtime.on_stop_move(&mut state, 1, -84_129, 238_971, -3_743, 100, &mut out);
        assert_eq!(packet_pos_xyz(&out, 1, 0x47), Some((-84_129, 238_971, -3_714)));
        assert!(!state.sessions[&1].in_water);
        assert!(setup_gauges_in(&out, 1).is_empty());

        // 2. (-83255, 238663, -3754): 0.007u inside RWV1 (-3753.993) and dz=32 below floor -3722
        //    snaps to -3722, stays Dry, and emits no breath gauge.
        let _ = state.hot_world.set_position(pid, -83_200.0, 238_663.0, -3_722.0);
        out.clear();
        runtime.on_stop_move(&mut state, 1, -83_255, 238_663, -3_754, 100, &mut out);
        assert_eq!(packet_pos_xyz(&out, 1, 0x47), Some((-83_255, 238_663, -3_722)));
        out.clear();
        runtime.on_validate_position(&mut state, 1, -83_255, 238_663, -3_754, 100, 0, &mut out);
        assert_eq!(packet_pos_xyz(&out, 1, 0x61), Some((-83_255, 238_663, -3_722)));
        out.clear();
        sync_water_state(
            &runtime.world_data,
            &mut state,
            1,
            -83_255,
            238_663,
            -3_754,
            1_000,
            &mut out,
        );
        assert!(!state.sessions[&1].in_water);
        assert_eq!(state.sessions[&1].liquid_status, l2_geodata_core::LiquidStatus::Dry);
        assert!(setup_gauges_in(&out, 1).is_empty());

        // 3. Upslope (-83255, 238760, -3754): dz=33 below floor -3721 (past old 32u cap)
        //    now snaps via navmesh fallback + L2G2_RAW_Z_SNAP_MAX_UP=36 and stays Dry.
        let _ = state.hot_world.set_position(pid, -83_200.0, 238_760.0, -3_721.0);
        out.clear();
        runtime.on_validate_position(&mut state, 1, -83_255, 238_760, -3_754, 100, 0, &mut out);
        assert_eq!(packet_pos_xyz(&out, 1, 0x61), Some((-83_255, 238_760, -3_721)));
        assert_eq!(state.hot_world.get_entity(pid).unwrap().z, -3_721.0);
        assert!(!state.sessions[&1].in_water);
        assert!(setup_gauges_in(&out, 1).is_empty());

        // 4. Negative control: dz=37 (> L2G2_RAW_Z_SNAP_MAX_UP=36) does not snap upward.
        let _ = state.hot_world.set_position(pid, -83_255.0, 238_760.0, -3_758.0);
        out.clear();
        runtime.on_validate_position(&mut state, 1, -83_255, 238_760, -3_758, 100, 0, &mut out);
        assert_eq!(packet_pos_xyz(&out, 1, 0x61), Some((-83_255, 238_760, -3_758)));
    }

    /// Builds a minimal `.l2g2` region with walkable `RNM1` quads plus optional
    /// non-walkable `BVH`-only triangles (e.g., railings, walls, closed doors)
    /// and a full-region `RWV1` water volume in raw UE2 coordinates.
    fn build_test_l2g2_rwv1_region_with_walls(
        rx: u8,
        ry: u8,
        origin_z: i32,
        quads: &[(f32, f32, f32, f32, f32)],
        extra_bvh_tris: &[[[f32; 3]; 3]],
        water_min_raw_z: f32,
        water_max_raw_z: f32,
    ) -> Arc<super::geodata::L2g2Region> {
        let crc32 = |bytes: &[u8]| -> u32 {
            let mut crc = !0u32;
            for &b in bytes {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    crc = if (crc & 1) != 0 {
                        (crc >> 1) ^ 0xEDB8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        };
        let wx = (i32::from(rx) - 20) * 32_768;
        let wy = (i32::from(ry) - 18) * 32_768;
        let wx_f = wx as f32;
        let wy_f = wy as f32;
        let mut tris: Vec<[[f32; 3]; 3]> =
            Vec::with_capacity(quads.len() * 2 + extra_bvh_tris.len());
        let mut min_b = [f32::INFINITY; 3];
        let mut max_b = [f32::NEG_INFINITY; 3];
        for &(x0, y0, x1, y1, z) in quads {
            let p0 = [x0, y0, z];
            let p1 = [x1, y0, z];
            let p2 = [x1, y1, z];
            let p3 = [x0, y1, z];
            tris.push([p0, p1, p2]);
            tris.push([p0, p2, p3]);
        }
        tris.extend_from_slice(extra_bvh_tris);
        for tri in &tris {
            for p in tri {
                for a in 0..3 {
                    min_b[a] = min_b[a].min(p[a]);
                    max_b[a] = max_b[a].max(p[a]);
                }
            }
        }

        let mut bvh = Vec::new();
        bvh.extend_from_slice(&((tris.len() * 3) as u32).to_le_bytes());
        bvh.extend_from_slice(&(tris.len() as u32).to_le_bytes());
        bvh.extend_from_slice(&1u32.to_le_bytes());
        bvh.extend_from_slice(&(0x02u32 | 0x04u32).to_le_bytes());
        for c in min_b {
            bvh.extend_from_slice(&c.to_le_bytes());
        }
        for c in max_b {
            bvh.extend_from_slice(&c.to_le_bytes());
        }
        bvh.extend_from_slice(&0.0f32.to_le_bytes());
        bvh.extend_from_slice(&0u32.to_le_bytes());
        for tri in &tris {
            for p in tri {
                for c in p {
                    bvh.extend_from_slice(&c.to_le_bytes());
                }
            }
        }
        for i in 0..(tris.len() * 3) as u32 {
            bvh.extend_from_slice(&i.to_le_bytes());
        }
        for c in min_b {
            bvh.extend_from_slice(&c.to_le_bytes());
        }
        for c in max_b {
            bvh.extend_from_slice(&c.to_le_bytes());
        }
        bvh.extend_from_slice(&0u32.to_le_bytes());
        bvh.extend_from_slice(&(tris.len() as u32).to_le_bytes());

        let n_quads = quads.len() as u32;
        let mut nm = Vec::new();
        nm.extend_from_slice(b"RNM1");
        nm.extend_from_slice(&[1, rx, ry, 16, 2, 0]);
        nm.extend_from_slice(&20u16.to_le_bytes());
        nm.extend_from_slice(&46u16.to_le_bytes());
        nm.extend_from_slice(&1u16.to_le_bytes());
        nm.extend_from_slice(&(n_quads * 4).to_le_bytes());
        nm.extend_from_slice(&n_quads.to_le_bytes());
        nm.extend_from_slice(&(n_quads * 4).to_le_bytes());
        nm.extend_from_slice(&0u32.to_le_bytes());
        nm.extend_from_slice(&n_quads.to_le_bytes());
        nm.extend_from_slice(&1u32.to_le_bytes());
        nm.extend_from_slice(&1u32.to_le_bytes());
        nm.extend_from_slice(&0u32.to_le_bytes());
        nm.extend_from_slice(&1u32.to_le_bytes());
        for &(x0, y0, x1, y1, z) in quads {
            let zq = z.round() as i16;
            for (px, py) in [(x0, y0), (x1, y0), (x1, y1), (x0, y1)] {
                let xc = ((px - wx_f) / 16.0).round() as u16;
                let yc = ((py - wy_f) / 16.0).round() as u16;
                nm.extend_from_slice(&xc.to_le_bytes());
                nm.extend_from_slice(&yc.to_le_bytes());
                nm.extend_from_slice(&zq.to_le_bytes());
            }
        }
        for i in 0..=n_quads {
            nm.extend_from_slice(&(i * 4).to_le_bytes());
        }
        for i in 0..(n_quads * 4) {
            nm.extend_from_slice(&i.to_le_bytes());
        }
        for _ in 0..(n_quads * 4) {
            nm.extend_from_slice(&u32::MAX.to_le_bytes());
        }
        for _ in 0..n_quads {
            nm.extend_from_slice(&[0u8, 0, 0, 0]);
        }
        nm.extend_from_slice(&0u32.to_le_bytes());
        nm.extend_from_slice(&n_quads.to_le_bytes());
        for i in 0..n_quads {
            nm.extend_from_slice(&i.to_le_bytes());
        }

        let mut rwv1 = Vec::new();
        rwv1.extend_from_slice(b"RWV1");
        rwv1.extend_from_slice(&[1u8, rx, ry, 0]);
        rwv1.extend_from_slice(&1u32.to_le_bytes());
        rwv1.extend_from_slice(&0u32.to_le_bytes());
        for v in [
            wx_f,
            wy_f,
            water_min_raw_z,
            wx_f + 32_768.0,
            wy_f + 32_768.0,
            water_max_raw_z,
        ] {
            rwv1.extend_from_slice(&v.to_le_bytes());
        }
        rwv1.extend_from_slice(&[0u8, 0, 0, 0]);
        rwv1.extend_from_slice(&water_max_raw_z.to_le_bytes());
        rwv1.extend_from_slice(&0.0f32.to_le_bytes());
        rwv1.extend_from_slice(&0.0f32.to_le_bytes());
        rwv1.extend_from_slice(&4u32.to_le_bytes());
        for [px, py] in [
            [wx_f, wy_f],
            [wx_f + 32_768.0, wy_f],
            [wx_f + 32_768.0, wy_f + 32_768.0],
            [wx_f, wy_f + 32_768.0],
        ] {
            rwv1.extend_from_slice(&px.to_le_bytes());
            rwv1.extend_from_slice(&py.to_le_bytes());
        }

        let sections = [
            (0x0002u16, 1u16, bvh),
            (0x0003u16, 1u16, nm),
            (0x0004u16, 0u16, rwv1),
        ];
        let dir_end = 64 + sections.len() * 24;
        let mut cursor = dir_end;
        let mut entries = Vec::new();
        for (kind, flags, payload) in &sections {
            let off = (cursor + 7) & !7;
            entries.push((*kind, *flags, crc32(payload), off as u64, payload.len() as u32));
            cursor = off + payload.len();
        }
        let mut out = vec![0u8; cursor];
        for (e, (_, _, payload)) in entries.iter().zip(sections.iter()) {
            let s = e.3 as usize;
            out[s..s + payload.len()].copy_from_slice(payload);
        }
        let payload_crc = crc32(&out[dir_end..]);
        for (i, e) in entries.iter().enumerate() {
            let p = 64 + i * 24;
            out[p..p + 2].copy_from_slice(&e.0.to_le_bytes());
            out[p + 2..p + 4].copy_from_slice(&e.1.to_le_bytes());
            out[p + 4..p + 8].copy_from_slice(&e.2.to_le_bytes());
            out[p + 8..p + 16].copy_from_slice(&e.3.to_le_bytes());
            out[p + 16..p + 20].copy_from_slice(&e.4.to_le_bytes());
            out[p + 20..p + 24].copy_from_slice(&e.4.to_le_bytes());
        }
        out[0..4].copy_from_slice(b"L2G2");
        out[4..6].copy_from_slice(&1u16.to_le_bytes());
        out[10] = rx;
        out[11] = ry;
        out[14] = 16;
        out[15] = 2;
        out[16..18].copy_from_slice(&4500u16.to_le_bytes());
        out[18..20].copy_from_slice(&46u16.to_le_bytes());
        out[20..22].copy_from_slice(&(entries.len() as u16).to_le_bytes());
        out[28..32].copy_from_slice(&payload_crc.to_le_bytes());
        let total_len = out.len() as u64;
        out[32..40].copy_from_slice(&total_len.to_le_bytes());
        out[40..44].copy_from_slice(&wx.to_le_bytes());
        out[44..48].copy_from_slice(&wy.to_le_bytes());
        out[48..52].copy_from_slice(&origin_z.to_le_bytes());
        out[52..56].copy_from_slice(&1u32.to_le_bytes());
        let hcrc = crc32(&out[0..64]);
        out[24..28].copy_from_slice(&hcrc.to_le_bytes());
        Arc::new(super::geodata::L2g2Region::from_bytes(&out).expect("decode walled rwv1 l2g2"))
    }

    fn double_sided_x_wall_tris(
        wall_x: f32,
        y0: f32,
        y1: f32,
        z0: f32,
        z1: f32,
    ) -> [[[f32; 3]; 3]; 4] {
        let p0 = [wall_x, y0, z0];
        let p1 = [wall_x, y1, z0];
        let p2 = [wall_x, y1, z1];
        let p3 = [wall_x, y0, z1];
        [
            [p0, p1, p2],
            [p0, p2, p3],
            [p0, p2, p1],
            [p0, p3, p2],
        ]
    }

    fn has_action_failed(cmds: &[OutboundCmd]) -> bool {
        cmds.iter().any(|cmd| {
            matches!(cmd, OutboundCmd::Send(_, frame)
                if unframe_body(frame).ok().and_then(|b| b.first().copied()) == Some(0x25))
        })
    }

    #[test]
    fn gentle_beach_server_and_raw_ue2_surface_and_bed_clicks() {
        let (_tmp, runtime, char_id) = setup_magic_shop_l2g2_runtime("gentle_beach_clicks");
        let pid = char_id as u32;
        let mut state = runtime.state.lock().unwrap();
        let (run_spd, swim_spd) = {
            let a = state.sessions[&1].actor.as_ref().unwrap();
            (a.run_speed, a.swim_speed)
        };
        assert_ne!(run_spd, swim_spd);
        // Sea raw -3780 -> server -3754.
        // Low shore (y=240000..240400): raw -3766 -> srv -3740 (+14u <= sh_i + 32).
        // High shore (y=240600..241000): raw -3732 -> srv -3706 (+48u > sh_i + 32).
        // Gentle wading seabed (x=-85000..-84600): raw -3816 -> srv -3790 (depth 36u < 48u).
        // Swim seabed (x=-84600..-84200): raw -3846 -> srv -3820 (depth 66u > 48u).
        let region = build_test_l2g2_rwv1_region(
            17,
            25,
            -4_682,
            &[
                (-85_504.0, 240_000.0, -85_000.0, 240_400.0, -3_766.0),
                (-85_504.0, 240_600.0, -85_000.0, 241_000.0, -3_732.0),
                (-85_000.0, 240_000.0, -84_600.0, 241_000.0, -3_816.0),
                (-84_600.0, 240_000.0, -84_200.0, 241_000.0, -3_846.0),
            ],
            -4_780.0,
            -3_780.0,
        );
        state.geodata.register_test_l2g2_region(17, 25, region);

        for (label, start_xyz, y) in [
            ("low_shore", (-85_200.0, 240_200.0, -3_740.0), 240_200),
            ("high_shore", (-85_200.0, 240_800.0, -3_706.0), 240_800),
        ] {
            for (click_label, dst_x, dst_z, expected_z, expected_spd) in [
                ("wade_srv_surf", -84_900, -3_754, -3_754, run_spd),
                ("wade_raw_surf", -84_900, -3_780, -3_780, run_spd),
                ("wade_srv_bed", -84_900, -3_790, -3_790, run_spd),
                ("wade_raw_bed", -84_900, -3_816, -3_790, run_spd),
                ("swim_srv_surf", -84_400, -3_754, -3_754, swim_spd),
                ("swim_raw_surf", -84_400, -3_780, -3_780, swim_spd),
                ("swim_srv_bed", -84_400, -3_820, -3_820, swim_spd),
                ("swim_raw_bed", -84_400, -3_846, -3_820, swim_spd),
            ] {
                {
                    let s = state.sessions.get_mut(&1).unwrap();
                    s.in_water = false;
                    s.liquid_status = l2_geodata_core::LiquidStatus::Dry;
                }
                let _ = state.hot_world.set_position(pid, start_xyz.0, start_xyz.1, start_xyz.2);
                let mut out = Vec::new();
                assert!(
                    start_player_move_to(
                        &mut state,
                        1,
                        dst_x,
                        y,
                        dst_z,
                        &runtime.world_data.water_zones,
                        &mut out,
                    ),
                    "{label}/{click_label} should be accepted"
                );
                assert_eq!(
                    first_move_dest(&out),
                    Some((dst_x, y, expected_z)),
                    "{label}/{click_label} dest mismatch"
                );
                assert_eq!(
                    state.hot_world.get_entity(pid).unwrap().move_speed,
                    expected_spd as f32,
                    "{label}/{click_label} speed mismatch"
                );
            }
        }

        // Directly verify high-shore dry->wet does not collapse lo to 0.0 (dry_dist 200 > wet_dist 100).
        match trace_partial_water_move(
            &mut state.geodata,
            &runtime.world_data.water_zones,
            (-85_200, 240_800, -3_706),
            -3_706,
            (-84_900, 240_800, -3_754),
            -3_790,
            None,
            Some(-3_754.0),
            true,
            true,
        ) {
            PartialWaterTrace::Reached(end, swim) => {
                assert_eq!(end, (-84_900, 240_800, -3_754));
                assert!(!swim, "dry_dist=200 > wet_dist=100 must keep run speed until waterline");
            }
            _ => panic!("expected high-shore dry->wet trace to reach water"),
        }
    }

    #[test]
    fn shallow_wading_raw_ue2_surface_click_stays_wading_no_breath_bar() {
        let (_tmp, runtime, char_id) = setup_magic_shop_l2g2_runtime("shallow_wading_raw");
        let pid = char_id as u32;
        let mut state = runtime.state.lock().unwrap();
        let run_spd = state.sessions[&1].actor.as_ref().unwrap().run_speed;
        // Dry shore srv -3740, shallow wading bed raw -3792 -> srv -3766 (depth 12u < 18u vs sea -3754).
        let region = build_test_l2g2_rwv1_region(
            17,
            25,
            -4_682,
            &[
                (-85_504.0, 240_000.0, -85_000.0, 240_400.0, -3_766.0),
                (-85_000.0, 240_000.0, -84_600.0, 240_400.0, -3_792.0),
            ],
            -4_780.0,
            -3_780.0,
        );
        state.geodata.register_test_l2g2_region(17, 25, region);

        let _ = state.hot_world.set_position(pid, -85_100.0, 240_200.0, -3_740.0);
        let mut out = Vec::new();
        // RawUe2 surface click (-3780) is 14u below shallow seabed (-3766); Fix 4 clamps it up to -3766.
        assert!(start_player_move_to(
            &mut state,
            1,
            -84_900,
            240_200,
            -3_780,
            &runtime.world_data.water_zones,
            &mut out,
        ));
        assert_eq!(first_move_dest(&out), Some((-84_900, 240_200, -3_766)));
        assert_eq!(state.hot_world.get_entity(pid).unwrap().move_speed, run_spd as f32);

        out.clear();
        sync_water_state(
            &runtime.world_data,
            &mut state,
            1,
            -84_900,
            240_200,
            -3_766,
            1_000,
            &mut out,
        );
        assert_eq!(
            state.sessions[&1].liquid_status,
            l2_geodata_core::LiquidStatus::Wading
        );
        assert!(!state.sessions[&1].in_water);
        assert!(setup_gauges_in(&out, 1).is_empty());
    }

    #[test]
    fn high_shore_wet_to_dry_swim_exit() {
        let (_tmp, runtime, char_id) = setup_magic_shop_l2g2_runtime("high_shore_wet_to_dry");
        let pid = char_id as u32;
        let mut state = runtime.state.lock().unwrap();
        let swim_spd = state.sessions[&1].actor.as_ref().unwrap().swim_speed;
        // High beach raw -3732 -> srv -3706 (sh_i + 48 > sh_i + 32, <= PLAYER_MOVE_GEO_MAX_Z_DIFF=64).
        let region = build_test_l2g2_rwv1_region(
            17,
            25,
            -4_682,
            &[
                (-85_504.0, 240_000.0, -85_000.0, 240_400.0, -3_732.0),
                (-85_000.0, 240_000.0, -84_600.0, 240_400.0, -4_682.0),
            ],
            -4_780.0,
            -3_780.0,
        );
        state.geodata.register_test_l2g2_region(17, 25, region);

        for (label, dst_z) in [("server_z", -3_706), ("raw_ue2_z", -3_732)] {
            {
                let s = state.sessions.get_mut(&1).unwrap();
                s.in_water = true;
                s.liquid_status = l2_geodata_core::LiquidStatus::SurfaceSwim;
            }
            let _ = state.hot_world.set_position(pid, -84_900.0, 240_200.0, -3_754.0);
            let mut out = Vec::new();
            assert!(
                start_player_move_to(
                    &mut state,
                    1,
                    -85_100,
                    240_200,
                    dst_z,
                    &runtime.world_data.water_zones,
                    &mut out,
                ),
                "{label} high-shore exit should succeed"
            );
            assert_eq!(first_move_dest(&out), Some((-85_100, 240_200, -3_706)));
            assert_eq!(state.hot_world.get_entity(pid).unwrap().move_speed, swim_spd as f32);

            out.clear();
            sync_water_state(
                &runtime.world_data,
                &mut state,
                1,
                -85_100,
                240_200,
                -3_706,
                1_200,
                &mut out,
            );
            assert_eq!(state.sessions[&1].liquid_status, l2_geodata_core::LiquidStatus::Dry);
            assert!(!state.sessions[&1].in_water);
            assert!(setup_gauges_in(&out, 1).is_empty());
        }
    }

    #[test]
    fn shore_railing_wall_and_cliff_block_water_transitions() {
        let (_tmp, runtime, char_id) = setup_magic_shop_l2g2_runtime("shore_blockers");
        let pid = char_id as u32;
        let mut state = runtime.state.lock().unwrap();
        let mut walls = Vec::new();
        // Low-shore railing at x=-84999.0 (raw -3780..-3710 -> srv -3754..-3684).
        walls.extend_from_slice(&double_sided_x_wall_tris(
            -84_999.0, 240_000.0, 240_400.0, -3_780.0, -3_710.0,
        ));
        // High-shore railing at x=-84999.0 (raw -3726..-3666 -> srv -3700..-3640).
        walls.extend_from_slice(&double_sided_x_wall_tris(
            -84_999.0, 240_600.0, 241_000.0, -3_726.0, -3_666.0,
        ));
        let region = build_test_l2g2_rwv1_region_with_walls(
            17,
            25,
            -4_682,
            &[
                // Low shore srv -3740 (with railing at x=-84999).
                (-95_500.0, 240_000.0, -85_000.0, 240_400.0, -3_766.0),
                // High shore srv -3700 (sh_i + 54, with railing at x=-84999).
                (-85_504.0, 240_600.0, -85_000.0, 241_000.0, -3_726.0),
                // Sheer cliff srv -3674 (sh_i + 80 > PLAYER_MOVE_GEO_MAX_Z_DIFF=64).
                (-85_504.0, 241_200.0, -85_000.0, 241_600.0, -3_700.0),
                // Open ocean seabed srv -4656 across all three lanes.
                (-85_000.0, 240_000.0, -84_000.0, 241_600.0, -4_682.0),
            ],
            &walls,
            -4_780.0,
            -3_780.0,
        );
        state.geodata.register_test_l2g2_region(17, 25, region);

        // 1. Low-shore railing clamps when approaching from 50u back.
        let _ = state.hot_world.set_position(pid, -85_050.0, 240_200.0, -3_740.0);
        let mut out = Vec::new();
        assert!(start_player_move_to(
            &mut state,
            1,
            -84_850,
            240_200,
            -3_754,
            &runtime.world_data.water_zones,
            &mut out,
        ));
        let clamped = first_move_dest(&out).expect("low railing should clamp");
        assert!(clamped.0 <= -85_000 && clamped.2 == -3_740, "got {clamped:?}");

        // 2. Low-shore railing rejects when starting <16u behind the railing.
        let _ = state.hot_world.set_position(pid, -85_008.0, 240_200.0, -3_740.0);
        out.clear();
        assert!(!start_player_move_to(
            &mut state,
            1,
            -84_850,
            240_200,
            -3_754,
            &runtime.world_data.water_zones,
            &mut out,
        ));
        assert!(has_action_failed(&out));

        // 3. Long-move (>9900u) cap call site also clamps at the waterline railing.
        let _ = state.hot_world.set_position(pid, -94_500.0, 240_200.0, -3_740.0);
        out.clear();
        assert!(start_player_move_to(
            &mut state,
            1,
            -84_200,
            240_200,
            -3_754,
            &runtime.world_data.water_zones,
            &mut out,
        ));
        let long_clamped = first_move_dest(&out).expect("long move should clamp at railing");
        assert!(long_clamped.0 <= -85_000 && long_clamped.2 == -3_740, "got {long_clamped:?}");

        // 4. High-shore railing clamps on the high edge instead of stepping into water.
        let _ = state.hot_world.set_position(pid, -85_050.0, 240_800.0, -3_700.0);
        out.clear();
        assert!(start_player_move_to(
            &mut state,
            1,
            -84_850,
            240_800,
            -3_754,
            &runtime.world_data.water_zones,
            &mut out,
        ));
        let high_clamped = first_move_dest(&out).expect("high railing should clamp");
        assert!(high_clamped.0 <= -85_000 && high_clamped.2 == -3_700, "got {high_clamped:?}");

        // 5. Sheer cliff (sh_i + 80 > 64) clamps in water during wet->dry exit.
        {
            let s = state.sessions.get_mut(&1).unwrap();
            s.in_water = true;
            s.liquid_status = l2_geodata_core::LiquidStatus::SurfaceSwim;
        }
        let _ = state.hot_world.set_position(pid, -84_900.0, 241_400.0, -3_754.0);
        out.clear();
        assert!(start_player_move_to(
            &mut state,
            1,
            -85_100,
            241_400,
            -3_674,
            &runtime.world_data.water_zones,
            &mut out,
        ));
        let cliff_clamped = first_move_dest(&out).expect("sheer cliff should clamp in water");
        assert!(
            cliff_clamped.0 >= -85_000 && cliff_clamped.2 == -3_754,
            "swimmer must not climb sheer cliff, got {cliff_clamped:?}"
        );
    }

    #[test]
    fn magic_shop_and_admin_buff_500_speed_preserve_movement_and_water() {
        let (_tmp, runtime, char_id) = setup_magic_shop_l2g2_runtime("admin_buff_500_move");
        let pid = char_id as u32;
        let mut state = runtime.state.lock().unwrap();
        let now_ms = state.wall_clock.now_ms();
        {
            let s = state.sessions.get_mut(&1).unwrap();
            s.admin_buff_active = true;
        }
        let mut out = Vec::new();
        super::super::effects::refresh_player_after_effect_change(
            &runtime.world_data,
            &runtime.store,
            &mut state,
            1,
            now_ms,
            true,
            &mut out,
        );
        let (run_spd, swim_spd) = {
            let a = state.sessions[&1].actor.as_ref().unwrap();
            (a.run_speed, a.swim_speed)
        };
        assert_eq!(run_spd, super::super::admin_buff::ADMIN_BUFF_RUN_SPEED);
        assert_eq!(swim_spd, super::super::admin_buff::ADMIN_BUFF_SWIM_SPEED);

        // 1. Magic Shop dry-land move with raw -26u click runs at 500 u/s, snaps to -3730, no breath bar.
        let _ = state.hot_world.set_position(pid, -84_900.0, 240_937.0, -3_730.0);
        out.clear();
        assert!(start_player_move_to(
            &mut state,
            1,
            -84_200,
            240_937,
            -3_755,
            &runtime.world_data.water_zones,
            &mut out,
        ));
        assert_eq!(first_move_dest(&out), Some((-84_200, 240_937, -3_730)));
        assert_eq!(state.hot_world.get_entity(pid).unwrap().move_speed, 500.0);

        let _ = state.hot_world.step_movement(1.0, false);
        let stepped = state.hot_world.get_entity(pid).unwrap();
        assert!((stepped.x - (-84_400.0)).abs() < 1e-2, "expected 500u step, got x={}", stepped.x);

        // Within 512u sqrt(STOP_MOVE_TOLERANCE_SQ): accepts raw -3755 at -84400 without rubberbanding or wetting.
        out.clear();
        runtime.on_validate_position(&mut state, 1, -84_400, 240_937, -3_755, 100, 0, &mut out);
        assert_eq!(packet_pos_xyz(&out, 1, 0x61), Some((-84_400, 240_937, -3_730)));
        assert!(!state.sessions[&1].in_water);
        assert!(setup_gauges_in(&out, 1).is_empty());

        // 2. Dry beach -> deep ocean under .adminbuff stays at 500 u/s and enters SurfaceSwim cleanly.
        let _ = state.hot_world.set_position(pid, -85_250.0, 240_937.0, -3_740.0);
        out.clear();
        assert!(start_player_move_to(
            &mut state,
            1,
            -86_000,
            240_937,
            -3_754,
            &runtime.world_data.water_zones,
            &mut out,
        ));
        assert_eq!(first_move_dest(&out), Some((-86_000, 240_937, -3_754)));
        assert_eq!(state.hot_world.get_entity(pid).unwrap().move_speed, 500.0);

        out.clear();
        sync_water_state(
            &runtime.world_data,
            &mut state,
            1,
            -86_000,
            240_937,
            -3_754,
            now_ms + 500,
            &mut out,
        );
        assert_eq!(state.sessions[&1].liquid_status, l2_geodata_core::LiquidStatus::SurfaceSwim);
        assert!(state.sessions[&1].in_water);
        assert!(setup_gauges_in(&out, 1).is_empty());
    }

    #[test]
    fn under_pier_wet_to_dry_stays_wet_under_overhead_deck() {
        let (_tmp, runtime, char_id) = setup_magic_shop_l2g2_runtime("under_pier_wet_to_dry");
        let pid = char_id as u32;
        let mut state = runtime.state.lock().unwrap();
        // Mirrors p4246 (deck raw -3685 -> srv -3659, +95u above sea -3754) and
        // p4280 (deck raw -3675.76 -> srv -3649.76, +104u above sea -3754) over seabed -3854.
        let region = build_test_l2g2_rwv1_region(
            17,
            25,
            -4_682,
            &[
                // Dry beach srv -3740.
                (-85_504.0, 240_000.0, -85_000.0, 240_800.0, -3_766.0),
                // Under-pier seabed srv -3854.
                (-85_000.0, 240_000.0, -84_400.0, 240_800.0, -3_880.0),
                // Overhead pier deck p4246 (raw -3685.02 -> srv -3659.02).
                (-84_960.0, 240_000.0, -84_700.0, 240_400.0, -3_685.02),
                // Overhead pier deck p4280 (raw -3675.76 -> srv -3649.76).
                (-84_960.0, 240_400.0, -84_700.0, 240_800.0, -3_675.76),
            ],
            -4_780.0,
            -3_780.0,
        );
        state.geodata.register_test_l2g2_region(17, 25, region);

        for (label, y) in [("p4246", 240_200), ("p4280", 240_600)] {
            assert!(
                is_shore_sample_wet(
                    &mut state.geodata,
                    &runtime.world_data.water_zones,
                    -84_800,
                    y,
                    -3_754,
                    true,
                ),
                "{label} under-pier sample must stay wet via Stage 1 seabed hit"
            );
            {
                let s = state.sessions.get_mut(&1).unwrap();
                s.in_water = true;
                s.liquid_status = l2_geodata_core::LiquidStatus::SurfaceSwim;
            }
            let _ = state.hot_world.set_position(pid, -84_600.0, y as f32, -3_754.0);
            let mut out = Vec::new();
            assert!(
                start_player_move_to(
                    &mut state,
                    1,
                    -85_100,
                    y,
                    -3_740,
                    &runtime.world_data.water_zones,
                    &mut out,
                ),
                "{label} swim exit under pier should reach dry beach"
            );
            assert_eq!(first_move_dest(&out), Some((-85_100, y, -3_740)));
        }
    }

    #[test]
    fn synthetic_dune_above_sh_plus_32_stays_dry_in_shore_trace() {
        let (_tmp, runtime, _char_id) = setup_magic_shop_l2g2_runtime("synthetic_dune");
        let mut state = runtime.state.lock().unwrap();
        // Inland shore srv -3720 (sh_i + 34), stepped dune -3696 (sh_i + 58) -> crest -3674
        // (sh_i + 80, <= 128; each step <= 24u so walk_straight_end climbs cleanly), seabed -4656.
        let region = build_test_l2g2_rwv1_region(
            17,
            25,
            -4_682,
            &[
                (-85_300.0, 240_000.0, -85_100.0, 240_400.0, -3_746.0),
                (-85_100.0, 240_000.0, -85_050.0, 240_400.0, -3_722.0),
                (-85_050.0, 240_000.0, -85_000.0, 240_400.0, -3_700.0),
                (-85_000.0, 240_000.0, -84_600.0, 240_400.0, -4_682.0),
            ],
            -4_780.0,
            -3_780.0,
        );
        state.geodata.register_test_l2g2_region(17, 25, region);

        for (x, label) in [(-85_075, "mid_slope"), (-85_025, "crest")] {
            assert!(
                !is_shore_sample_wet(
                    &mut state.geodata,
                    &runtime.world_data.water_zones,
                    x,
                    240_200,
                    -3_754,
                    true,
                ),
                "dune {label} must stay dry via Stage 2 fallback"
            );
        }
        // Inland (-85150, -3720) across dune (-85100..-85000, -3696/-3674) to ocean (-84900, -3754):
        // dry_dist=150 > wet_dist=100, so lo must NOT collapse to 0.0 (use_swim_speed == false).
        match trace_partial_water_move(
            &mut state.geodata,
            &runtime.world_data.water_zones,
            (-85_150, 240_200, -3_720),
            -3_720,
            (-84_900, 240_200, -3_754),
            -4_656,
            None,
            Some(-3_754.0),
            true,
            true,
        ) {
            PartialWaterTrace::Reached(end, swim) => {
                assert_eq!(end, (-84_900, 240_200, -3_754));
                assert!(!swim, "dune must remain dry so lo stays at -85000 (dry_dist=150 > wet_dist=100)");
            }
            PartialWaterTrace::Clamped(stop, swim) => {
                panic!("expected trace across synthetic dune to reach ocean, got Clamped({stop:?}, {swim})")
            }
            PartialWaterTrace::Rejected => {
                panic!("expected trace across synthetic dune to reach ocean, got Rejected")
            }
        }
        // wet->dry heading toward the dune crest (-3674 = sh_i + 80 > 64) keeps the dune dry
        // and clamps in water at its ocean edge instead of swimming onto it.
        match trace_partial_water_move(
            &mut state.geodata,
            &runtime.world_data.water_zones,
            (-84_900, 240_200, -3_754),
            -4_656,
            (-85_025, 240_200, -3_674),
            -3_674,
            Some(-3_754.0),
            None,
            true,
            true,
        ) {
            PartialWaterTrace::Clamped(stop, swim) => {
                assert!(stop.0 >= -85_000 && stop.2 == -3_754 && swim, "got ({stop:?}, {swim})");
            }
            _ => panic!("expected wet->dry into high dune to clamp at ocean edge"),
        }
    }

    #[test]
    fn lerp_xy_rounding_edge_executes_non_degenerate_waterline_check() {
        let (_tmp, runtime, _char_id) = setup_magic_shop_l2g2_runtime("lerp_xy_edge");
        let mut state = runtime.state.lock().unwrap();
        let make_overhang_region = |with_railing: bool| {
            let walls = if with_railing {
                double_sided_x_wall_tris(-84_999.0, 240_000.0, 240_400.0, -3_780.0, -3_660.0)
                    .to_vec()
            } else {
                Vec::new()
            };
            // High dry dock srv -3700 (sh_i + 54) ends at x=-85000 while seabed srv -4656 extends
            // under the edge (-85000.5). At x=-85000, Stage 1 probes sh_i+32 (-3722 < -3700) and
            // hits seabed -4656 -> wet=true, so binary search keeps lo=0.0 and lerp_xy(lo)==lerp_xy(hi).
            build_test_l2g2_rwv1_region_with_walls(
                17,
                25,
                -4_682,
                &[
                    (-85_504.0, 240_000.0, -85_000.0, 240_400.0, -3_726.0),
                    (-85_000.5, 240_000.0, -84_600.0, 240_400.0, -4_682.0),
                ],
                &walls,
                -4_780.0,
                -3_780.0,
            )
        };

        // 1. With railing at x=-84999 (between last_dry=-85000 and edge_wet=-84998):
        //    proves edge_wet advances non-degenerately and edge_ok ray check executes.
        state
            .geodata
            .register_test_l2g2_region(17, 25, make_overhang_region(true));
        assert!(
            is_shore_sample_wet(
                &mut state.geodata,
                &runtime.world_data.water_zones,
                -85_000,
                240_200,
                -3_754,
                true,
            ),
            "setup precondition: x=-85000 must read wet under Stage 1 so lo==0 and lerp_xy(lo)==lerp_xy(hi)"
        );
        assert!(matches!(
            trace_partial_water_move(
                &mut state.geodata,
                &runtime.world_data.water_zones,
                (-85_000, 240_200, -3_700),
                -3_700,
                (-84_800, 240_200, -3_754),
                -4_656,
                None,
                Some(-3_754.0),
                true,
                true,
            ),
            PartialWaterTrace::Rejected
        ));
        // Tiny remaining distance (rem == 2.0) also hits railing without overshoot/div-by-zero.
        assert!(matches!(
            trace_partial_water_move(
                &mut state.geodata,
                &runtime.world_data.water_zones,
                (-85_000, 240_200, -3_700),
                -3_700,
                (-84_998, 240_200, -3_754),
                -4_656,
                None,
                Some(-3_754.0),
                true,
                true,
            ),
            PartialWaterTrace::Rejected
        ));

        // 2. Without railing on identical geometry: both normal and rem==2.0 reach destination.
        state
            .geodata
            .register_test_l2g2_region(17, 25, make_overhang_region(false));
        assert!(matches!(
            trace_partial_water_move(
                &mut state.geodata,
                &runtime.world_data.water_zones,
                (-85_000, 240_200, -3_700),
                -3_700,
                (-84_800, 240_200, -3_754),
                -4_656,
                None,
                Some(-3_754.0),
                true,
                true,
            ),
            PartialWaterTrace::Reached((-84_800, 240_200, -3_754), true)
        ));
        assert!(matches!(
            trace_partial_water_move(
                &mut state.geodata,
                &runtime.world_data.water_zones,
                (-85_000, 240_200, -3_700),
                -3_700,
                (-84_998, 240_200, -3_754),
                -4_656,
                None,
                Some(-3_754.0),
                true,
                true,
            ),
            PartialWaterTrace::Reached((-84_998, 240_200, -3_754), true)
        ));
    }

    #[test]
    fn seabed_raw_z_snap_dz_33_and_37_negative_controls() {
        let (_tmp, runtime, char_id) = setup_magic_shop_l2g2_runtime("seabed_dz_33_37");
        let pid = char_id as u32;
        let mut state = runtime.state.lock().unwrap();
        let run_spd = state.sessions[&1].actor.as_ref().unwrap().run_speed;
        // Dry shore srv -3740, wading seabed raw -3816 -> srv -3790 (depth 36u vs sea -3754).
        let region = build_test_l2g2_rwv1_region(
            17,
            25,
            -4_682,
            &[
                (-85_504.0, 240_000.0, -85_000.0, 240_400.0, -3_766.0),
                (-85_000.0, 240_000.0, -84_600.0, 240_400.0, -3_816.0),
            ],
            -4_780.0,
            -3_780.0,
        );
        state.geodata.register_test_l2g2_region(17, 25, region);

        // dz=33 (<= L2G2_RAW_Z_SNAP_MAX_UP=36): RNM1 miss fallback returns fz=-3790 and Fix 4 clamps up.
        let _ = state.hot_world.set_position(pid, -85_100.0, 240_200.0, -3_740.0);
        let mut out = Vec::new();
        assert!(start_player_move_to(
            &mut state,
            1,
            -84_900,
            240_200,
            -3_823,
            &runtime.world_data.water_zones,
            &mut out,
        ));
        assert_eq!(first_move_dest(&out), Some((-84_900, 240_200, -3_790)));
        assert_eq!(state.hot_world.get_entity(pid).unwrap().move_speed, run_spd as f32);

        // dz=37 (> L2G2_RAW_Z_SNAP_MAX_UP=36): Fix 4 does NOT clamp, stand_point_walkable rejects.
        let _ = state.hot_world.set_position(pid, -85_100.0, 240_200.0, -3_740.0);
        out.clear();
        assert!(!start_player_move_to(
            &mut state,
            1,
            -84_900,
            240_200,
            -3_827,
            &runtime.world_data.water_zones,
            &mut out,
        ));
        assert!(has_action_failed(&out));
    }

    #[test]
    fn gentle_slope_rounding_band_exits_and_enters_without_premature_clamp() {
        let (_tmp, runtime, _char_id) = setup_magic_shop_l2g2_runtime("gentle_slope_rounding_band");
        let mut state = runtime.state.lock().unwrap();
        // Sea raw -3779.993164 -> srv -3753.993164 (sh_i = -3754).
        // Shelf at raw -3779.60 -> srv -3753.60 (inside [sh - 0.4, sh + 0.4]):
        // `geo.floor_z` rounds -3753.60 to -3754 (wet), while unrounded -3753.60
        // exceeds both `sh - 0.5` (-3754.493) and `(sh + 0.55) - 0.5` (-3753.943).
        // Second lane (y=240600..241000) adds a waterline railing to prove walls still block.
        let walls = double_sided_x_wall_tris(
            -84_980.0, 240_600.0, 241_000.0, -3_790.0, -3_700.0,
        );
        let region = build_test_l2g2_rwv1_region_with_walls(
            17,
            25,
            -4_682,
            &[
                // Lane 1 (open): dry beach srv -3740, rounding-band shelf srv -3753.60, seabed srv -3854.
                (-85_400.0, 240_000.0, -85_100.0, 240_400.0, -3_766.0),
                (-85_100.0, 240_000.0, -84_960.0, 240_400.0, -3_779.60),
                (-84_960.0, 240_000.0, -84_600.0, 240_400.0, -3_880.0),
                // Lane 2 (railing at x=-84980): identical rounding-band shelf.
                (-85_400.0, 240_600.0, -85_100.0, 241_000.0, -3_766.0),
                (-85_100.0, 240_600.0, -84_960.0, 241_000.0, -3_779.60),
                (-84_960.0, 240_600.0, -84_600.0, 241_000.0, -3_880.0),
            ],
            &walls,
            -4_779.993,
            -3_779.993_2,
        );
        state.geodata.register_test_l2g2_region(17, 25, region);
        let sea_sh = -3_753.993_2_f64;

        // Precondition: shelf rounds to -3754 so is_shore_sample_wet reads wet=true.
        assert_eq!(state.geodata.floor_z(-85_020, 240_200, -3_754), Some(-3_754));
        assert!(is_shore_sample_wet(
            &mut state.geodata,
            &runtime.world_data.water_zones,
            -85_020,
            240_200,
            -3_754,
            true,
        ));

        // 1. Open wet->dry exits fully onto dry beach without clamping inside the rounding band.
        match trace_partial_water_move(
            &mut state.geodata,
            &runtime.world_data.water_zones,
            (-84_700, 240_200, -3_754),
            -3_854,
            (-85_200, 240_200, -3_740),
            -3_740,
            Some(sea_sh),
            None,
            true,
            true,
        ) {
            PartialWaterTrace::Reached(end, swim) => {
                assert_eq!(end, (-85_200, 240_200, -3_740));
                assert!(swim);
            }
            PartialWaterTrace::Clamped(stop, swim) => {
                panic!("wet->dry clamped prematurely at ({stop:?}, {swim})")
            }
            PartialWaterTrace::Rejected => panic!("wet->dry unexpectedly rejected"),
        }

        // 2. Open dry->wet enters fully across the rounding band without clamping on step 1.
        match trace_partial_water_move(
            &mut state.geodata,
            &runtime.world_data.water_zones,
            (-85_200, 240_200, -3_740),
            -3_740,
            (-84_700, 240_200, -3_754),
            -3_854,
            None,
            Some(sea_sh),
            true,
            true,
        ) {
            PartialWaterTrace::Reached(end, swim) => {
                assert_eq!(end, (-84_700, 240_200, -3_754));
                assert!(swim);
            }
            PartialWaterTrace::Clamped(stop, swim) => {
                panic!("dry->wet clamped prematurely at ({stop:?}, {swim})")
            }
            PartialWaterTrace::Rejected => panic!("dry->wet unexpectedly rejected"),
        }

        // 3. Negative control: railing (normal[2] <= 0.5) inside the shelf still blocks both ways.
        match trace_partial_water_move(
            &mut state.geodata,
            &runtime.world_data.water_zones,
            (-84_700, 240_800, -3_754),
            -3_854,
            (-85_200, 240_800, -3_740),
            -3_740,
            Some(sea_sh),
            None,
            true,
            true,
        ) {
            PartialWaterTrace::Clamped(stop, swim) => {
                assert!(stop.0 >= -84_980 && swim, "wet->dry must stop east of railing, got ({stop:?}, {swim})");
            }
            other => panic!("expected wet->dry clamp at railing, got {}", matches!(other, PartialWaterTrace::Reached(..))),
        }
        match trace_partial_water_move(
            &mut state.geodata,
            &runtime.world_data.water_zones,
            (-85_200, 240_800, -3_740),
            -3_740,
            (-84_700, 240_800, -3_754),
            -3_854,
            None,
            Some(sea_sh),
            true,
            true,
        ) {
            PartialWaterTrace::Clamped(stop, _) => {
                assert!(stop.0 <= -84_980, "dry->wet must stop west of railing, got {stop:?}");
            }
            other => panic!("expected dry->wet clamp at railing, got {}", matches!(other, PartialWaterTrace::Reached(..))),
        }
    }

    fn console_int_messages_in(cmds: &[OutboundCmd], conn_id: u64) -> Vec<(i32, Vec<i32>)> {
        cmds.iter()
            .filter_map(|cmd| {
                let OutboundCmd::Send(cid, frame) = cmd else { return None };
                if *cid != conn_id { return None; }
                let body = unframe_body(frame).ok()?;
                if body.first() != Some(&0x64) || body.len() < 9 { return None; }
                let text_id = i32::from_le_bytes(body[1..5].try_into().ok()?);
                let count = i32::from_le_bytes(body[5..9].try_into().ok()?) as usize;
                let mut pos = 9;
                let mut vals = Vec::with_capacity(count);
                for _ in 0..count {
                    if pos + 8 > body.len() { break; }
                    pos += 4;
                    vals.push(i32::from_le_bytes(body[pos..pos + 4].try_into().ok()?));
                    pos += 4;
                }
                Some((text_id, vals))
            })
            .collect()
    }

    #[test]
    fn non_ti_l2j_water_zones_align_with_server_z_without_double_shift() {
        let data_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
        if !data_dir.join("Geodata/22_23.l2j").exists() || !data_dir.join("Geodata/18_23.l2j").exists() {
            return;
        }
        let (_tmp, base_rt) = super::super::clan::tests::setup_clan_runtime("non_ti_l2j_water_align");
        let wd = Arc::new(LoadedWorldData::load_from_dir(&data_dir).expect("load data"));
        let mut state = base_rt.state.into_inner().unwrap();
        state.geodata = geodata::NativeGeodata::new_with_format(
            data_dir.join("Geodata"),
            geodata::GeodataFormat::L2j,
        );
        let _ = state.geodata.stamp_water_zone_static_fields(&wd.water_zones);
        let runtime = GameRuntime {
            opts: base_rt.opts,
            world_data: wd,
            store: base_rt.store,
            admissions: base_rt.admissions,
            state: Mutex::new(state),
            tcp: base_rt.tcp,
            tick_stop: base_rt.tick_stop,
            perf: base_rt.perf,
        };
        let mut state = runtime.state.lock().unwrap();
        let p1 = super::super::clan::tests::spawn_clan_player(
            &runtime,
            &mut state,
            1,
            "headless-non-ti",
            "HeadlessNonTi",
            20,
        );
        let pid = p1 as u32;
        for (label, dry, shallow, deep) in [
            (
                "22_23",
                (95_744, 177_280, -3_736),
                (95_744, 177_424, -3_808),
                (95_744, 177_616, -3_896),
            ),
            (
                "18_23",
                (-56_336, 194_048, -3_736),
                (-56_560, 194_048, -3_808),
                (-56_768, 194_048, -3_896),
            ),
        ] {
            assert_eq!(
                query_water_surface_height(&state.geodata, &runtime.world_data.water_zones, deep.0, deep.1, -3_754, 0),
                Some(-3_754.0),
                "{label} deep server_z surface must resolve to -3754 without double-shift"
            );
            assert_eq!(
                query_water_surface_height(&state.geodata, &runtime.world_data.water_zones, deep.0, deep.1, -3_753, 0),
                None,
                "{label} +1u above server_z surface must stay dry at 0-band (no +26 double-shift)"
            );
            assert!(!is_point_in_water(&mut state.geodata, &runtime.world_data.water_zones, dry.0, dry.1, dry.2), "{label} dry shore");
            assert!(is_point_in_water(&mut state.geodata, &runtime.world_data.water_zones, deep.0, deep.1, -3_754), "{label} deep surface");
            let shallow_col = water_column_at(&mut state.geodata, &runtime.world_data.water_zones, shallow.0, shallow.1, shallow.2)
                .expect("shallow water column");
            assert_eq!(shallow_col.surface_server, -3_754.0, "{label} shallow surface");
            assert_eq!(shallow_col.depth_u(), 54.0, "{label} shallow depth (-3754 - -3808)");

            // dry -> deep server_z_surface (-3754) and shallow -> deep server_z_surface (-3754) must both succeed.
            for (step_label, start, start_swim) in [
                ("dry_to_deep", dry, false),
                ("shallow_to_deep", shallow, true),
            ] {
                let _ = state.hot_world.set_position(pid, start.0 as f32, start.1 as f32, start.2 as f32);
                if let Some(s) = state.sessions.get_mut(&1) {
                    s.in_water = start_swim;
                    s.liquid_status = if start_swim {
                        l2_geodata_core::LiquidStatus::Submerged
                    } else {
                        l2_geodata_core::LiquidStatus::Dry
                    };
                }
                let mut out = Vec::new();
                assert!(
                    start_player_move_to(
                        &mut state,
                        1,
                        deep.0,
                        deep.1,
                        -3_754,
                        &runtime.world_data.water_zones,
                        &mut out,
                    ),
                    "{label} {step_label} server_z_surface (-3754) must be accepted"
                );
                assert_eq!(
                    first_move_dest(&out),
                    Some((deep.0, deep.1, -3_754)),
                    "{label} {step_label} destination mismatch"
                );
            }
        }
    }

    #[test]
    fn validate_position_water_fall_immunity_ordering_and_airborne_fall_start_z() {
        let (_tmp, runtime, char_id) = setup_magic_shop_l2g2_runtime("fall_water_and_start_z");
        let pid = char_id as u32;
        let mut state = runtime.state.lock().unwrap();
        let max_hp = 1_000.0_f32;
        let _ = state
            .hot_world
            .set_vitals(pid, max_hp, max_hp, 100.0, 100.0, 0.0, 0.0);
        // Region (17, 25): RWV1 surface raw -3780 -> server -3754.
        // - x in [-85400, -85100]: dry shore srv -3740 (raw -3766)
        // - x in [-85100, -84900]: shallow wading shelf depth 48u (srv -3802, raw -3828)
        // - x in [-84900, -84700]: deep shelf depth 49u (srv -3803, raw -3829)
        // - x in [-84700, -84400]: deep ocean depth 902u (srv -4656, raw -4682)
        // Region (20, 18): flat dry terrain stepped downhill for airborne fall_start_z tests.
        let region = build_test_l2g2_rwv1_region(
            17,
            25,
            -4_682,
            &[
                (-85_400.0, 240_000.0, -85_100.0, 240_400.0, -3_766.0),
                (-85_100.0, 240_000.0, -84_900.0, 240_400.0, -3_828.0),
                (-84_900.0, 240_000.0, -84_700.0, 240_400.0, -3_829.0),
                (-84_700.0, 240_000.0, -84_400.0, 240_400.0, -4_682.0),
            ],
            -4_780.0,
            -3_780.0,
        );
        state.geodata.register_test_l2g2_region(17, 25, region);
        let reset_actor = |st: &mut WorldState, x: i32, y: i32, z: i32| {
            let _ = st.hot_world.set_vitals(pid, max_hp, max_hp, 100.0, 100.0, 0.0, 0.0);
            let _ = st.hot_world.set_position(pid, x as f32, y as f32, z as f32);
            if let Some(s) = st.sessions.get_mut(&1) {
                s.pending_appear = None;
                s.teleport_pending_until_ms = 0;
                s.falling_until_ms = 0;
                s.fall_start_z = None;
                s.in_water = false;
                s.liquid_status = l2_geodata_core::LiquidStatus::Dry;
                s.drown_at_ms = None;
                s.next_drown_tick_ms = None;
                s.mount_npc_id = 0;
            }
        };

        // 1. Deep water (depth=49u > 48u): 449u plunge deals 0 damage, no msg 296, no cooldown,
        //    and sync_water_state runs BEFORE fall evaluation (Submerged + SetupGauge 0x6d emitted).
        reset_actor(&mut state, -84_800, 240_200, -3_354);
        let mut out = Vec::new();
        runtime.on_validate_position(&mut state, 1, -84_800, 240_200, -3_803, 0, 0, &mut out);
        assert_eq!(state.hot_world.get_entity(pid).unwrap().hp, max_hp);
        assert!(console_int_messages_in(&out, 1).is_empty());
        assert_eq!(state.sessions[&1].falling_until_ms, 0);
        assert_eq!(state.sessions[&1].fall_start_z, None);
        assert!(state.sessions[&1].in_water);
        assert_eq!(state.sessions[&1].liquid_status, l2_geodata_core::LiquidStatus::Submerged);
        assert_eq!(setup_gauges_in(&out, 1), vec![(2, 60_000, 60_000)]);
        let gauge_idx = out.iter().position(|cmd| {
            matches!(cmd, OutboundCmd::Send(1, frame) if unframe_body(frame).ok().and_then(|b| b.first().copied()) == Some(0x6d))
        });
        let val_idx = out.iter().position(|cmd| {
            matches!(cmd, OutboundCmd::Send(1, frame) if unframe_body(frame).ok().and_then(|b| b.first().copied()) == Some(0x61))
        });
        assert!(
            matches!((gauge_idx, val_idx), (Some(g), Some(v)) if g < v),
            "sync_water_state SetupGauge (0x6d) must precede ValidateLocation (0x61), got gauge={gauge_idx:?} val={val_idx:?}"
        );

        // 2. Multi-packet airborne plunge over deep ocean (depth=902u): mid-air drop > 333u
        //    defers damage, and splashing onto surface -3754 yields 0 dmg and SurfaceSwim.
        reset_actor(&mut state, -84_550, 240_200, -3_350);
        out.clear();
        runtime.on_validate_position(&mut state, 1, -84_550, 240_200, -3_550, 0, 0, &mut out);
        assert_eq!(state.sessions[&1].fall_start_z, Some(-3_350));
        out.clear();
        runtime.on_validate_position(&mut state, 1, -84_550, 240_200, -3_700, 0, 0, &mut out);
        assert_eq!(state.hot_world.get_entity(pid).unwrap().hp, max_hp);
        assert_eq!(state.sessions[&1].fall_start_z, Some(-3_350));
        out.clear();
        runtime.on_validate_position(&mut state, 1, -84_550, 240_200, -3_754, 0, 0, &mut out);
        assert_eq!(state.hot_world.get_entity(pid).unwrap().hp, max_hp);
        assert!(console_int_messages_in(&out, 1).is_empty());
        assert_eq!(state.sessions[&1].falling_until_ms, 0);
        assert_eq!(state.sessions[&1].fall_start_z, None);
        assert!(state.sessions[&1].in_water);
        assert_eq!(state.sessions[&1].liquid_status, l2_geodata_core::LiquidStatus::SurfaceSwim);

        // 3. Shallow wading boundary (depth=48u <= 48u): 448u drop STILL deals fall damage!
        reset_actor(&mut state, -85_000, 240_200, -3_354);
        out.clear();
        runtime.on_validate_position(&mut state, 1, -85_000, 240_200, -3_802, 0, 0, &mut out);
        assert_eq!(state.hot_world.get_entity(pid).unwrap().hp, max_hp - 448.0);
        assert_eq!(console_int_messages_in(&out, 1), vec![(296, vec![448])]);
        assert!(state.sessions[&1].falling_until_ms > 0);
        assert_eq!(state.sessions[&1].fall_start_z, None);
        assert!(!state.sessions[&1].in_water);
        assert_eq!(state.sessions[&1].liquid_status, l2_geodata_core::LiquidStatus::Wading);

        // 4. Deep water fall immunity on pure `.l2j` region (`water_zones` shifted +26u).
        let zb = (-3_900i16).to_le_bytes();
        state
            .geodata
            .register_test_region(20, 18, vec![0i32; 65_536], vec![0u8, zb[0], zb[1]])
            .unwrap();
        let mut wd_l2j = LoadedWorldData::minimal_builtin();
        wd_l2j.water_zones.push(l2_world_data::zones::WaterZone {
            id: 99_999,
            shape: l2_world_data::zones::WaterZoneShape::Cuboid,
            min_x: 0,
            max_x: 1_000,
            min_y: 0,
            max_y: 1_000,
            min_z: -4_000,
            max_z: -3_754,
        });
        let l2j_rt = GameRuntime {
            opts: runtime.opts.clone(),
            world_data: Arc::new(wd_l2j),
            store: Arc::clone(&runtime.store),
            admissions: SessionAdmissionBook::new(),
            state: Mutex::new(WorldState {
                sim: WorldSim::default(),
                sessions: HashMap::new(),
                char_to_conn: HashMap::new(),
                hot_world: HotWorldEngine::new(DEFAULT_SPATIAL_CELL_SIZE).unwrap(),
                aoi_grid: SpatialGrid2D::new(DEFAULT_SPATIAL_CELL_SIZE).unwrap(),
                npc_world: NpcWorld::new(0),
                ground_items: GroundItemWorld::new(),
                geodata: geodata::NativeGeodata::new_with_format(
                    std::path::PathBuf::new(),
                    geodata::GeodataFormat::L2j,
                ),
                arena_duel: None,
                clock: MultiRateClock::new(0),
                wall_clock: WallClock::new(),
                tick_count: 0,
                last_committed_pos: HashMap::new(),
                last_checkpoint_ms: 0,
                closing: false,
                scratch_combat_conns: Vec::new(),
                aoi_online_scratch: Vec::new(),
                aoi_scratch_ids: Vec::new(),
                aoi_desired_actors: HashSet::new(),
                aoi_desired_npcs: HashSet::new(),
                aoi_desired_ground_items: HashSet::new(),
                aoi_arrived_actors: Vec::new(),
                aoi_departed_actors: Vec::new(),
                aoi_arrived_npcs: Vec::new(),
                aoi_departed_npcs: Vec::new(),
                aoi_arrived_ground_items: Vec::new(),
                aoi_departed_ground_items: Vec::new(),
            }),
            tcp: Mutex::new(None),
            tick_stop: (Mutex::new(false), Condvar::new()),
            perf: Default::default(),
        };
        let mut l2j_st = l2j_rt.state.lock().unwrap();
        l2j_st
            .geodata
            .register_test_region(20, 18, vec![0i32; 65_536], vec![0u8, zb[0], zb[1]])
            .unwrap();
        let l2j_cid = super::super::clan::tests::spawn_clan_player(
            &l2j_rt,
            &mut l2j_st,
            1,
            "headless-l2j-fall",
            "HeadlessL2jF",
            20,
        ) as u32;
        let _ = l2j_st
            .hot_world
            .set_vitals(l2j_cid, max_hp, max_hp, 100.0, 100.0, 0.0, 0.0);
        let _ = l2j_st.hot_world.set_position(l2j_cid, 500.0, 500.0, -3_300.0);
        if let Some(s) = l2j_st.sessions.get_mut(&1) {
            s.pending_appear = None;
            s.teleport_pending_until_ms = 0;
            s.falling_until_ms = 0;
            s.fall_start_z = None;
        }
        out.clear();
        l2j_rt.on_validate_position(&mut l2j_st, 1, 500, 500, -3_754, 0, 0, &mut out);
        assert_eq!(l2j_st.hot_world.get_entity(l2j_cid).unwrap().hp, max_hp);
        assert!(console_int_messages_in(&out, 1).is_empty());
        assert_eq!(l2j_st.sessions[&1].falling_until_ms, 0);
        assert!(l2j_st.sessions[&1].in_water);
        drop(l2j_st);

        // 5. Dry multi-packet airborne cliff fall accumulates apex -> landing (0 -> -150 -> -300 -> -400).
        let region_dry = build_test_l2g2_rwv1_region(
            20,
            18,
            -400,
            &[
                (0.0, 0.0, 200.0, 200.0, -26.0),        // srv 0
                (200.0, 0.0, 400.0, 200.0, -126.0),     // srv -100
                (400.0, 0.0, 600.0, 200.0, -226.0),     // srv -200
                (600.0, 0.0, 800.0, 200.0, -326.0),     // srv -300
                (800.0, 0.0, 1_000.0, 200.0, -426.0),   // srv -400
                (0.0, 500.0, 1_000.0, 1_000.0, -426.0),      // srv -400 cliff bottom
                (32_500.0, 500.0, 32_768.0, 1_000.0, -426.0), // srv -400 border edge next to unloaded (21, 18)
            ],
            -4_780.0,
            -4_680.0,
        );
        state.geodata.register_test_l2g2_region(20, 18, region_dry);
        // 5a. Downhill walking across grounded steps (0 -> -100 -> -200 -> -300 -> -400) never accumulates fall distance.
        reset_actor(&mut state, 100, 100, 0);
        for (x, z) in [(300, -100), (500, -200), (700, -300), (900, -400)] {
            out.clear();
            runtime.on_validate_position(&mut state, 1, x, 100, z, 0, 0, &mut out);
            assert_eq!(state.sessions[&1].fall_start_z, None);
            assert_eq!(state.hot_world.get_entity(pid).unwrap().hp, max_hp);
            assert!(console_int_messages_in(&out, 1).is_empty());
        }
        // 5b. Airborne drop across 3 packets (0 -> -150 -> -300 -> -400) fires 400 damage on landing.
        reset_actor(&mut state, 500, 750, 0);
        out.clear();
        runtime.on_validate_position(&mut state, 1, 500, 750, -150, 0, 0, &mut out);
        assert_eq!(state.sessions[&1].fall_start_z, Some(0));
        out.clear();
        runtime.on_validate_position(&mut state, 1, 500, 750, -300, 0, 0, &mut out);
        assert_eq!(state.sessions[&1].fall_start_z, Some(0));
        assert_eq!(state.hot_world.get_entity(pid).unwrap().hp, max_hp);
        out.clear();
        runtime.on_validate_position(&mut state, 1, 500, 750, -400, 0, 0, &mut out);
        assert_eq!(state.hot_world.get_entity(pid).unwrap().hp, max_hp - 400.0);
        assert_eq!(console_int_messages_in(&out, 1), vec![(296, vec![400])]);
        assert_eq!(state.sessions[&1].fall_start_z, None);

        // 5c. Walking downhill across unloaded region (21, 18) must not accumulate fall_start_z
        //     or trigger spurious fall damage when entering loaded walkable ground in (20, 18).
        reset_actor(&mut state, 33_000, 750, 0);
        for (x, z) in [(32_900, -200), (32_800, -400)] {
            out.clear();
            runtime.on_validate_position(&mut state, 1, x, 750, z, 0, 0, &mut out);
            assert_eq!(state.sessions[&1].fall_start_z, None);
            assert_eq!(state.hot_world.get_entity(pid).unwrap().hp, max_hp);
            assert!(console_int_messages_in(&out, 1).is_empty());
        }
        out.clear();
        runtime.on_validate_position(&mut state, 1, 32_700, 750, -400, 0, 0, &mut out);
        assert_eq!(state.sessions[&1].fall_start_z, None);
        assert_eq!(state.hot_world.get_entity(pid).unwrap().hp, max_hp);
        assert!(console_int_messages_in(&out, 1).is_empty());
        assert_eq!(state.sessions[&1].falling_until_ms, 0);

        // 5d. Reset hooks: flying, teleport, and logout clear fall_start_z.
        reset_actor(&mut state, 500, 750, 0);
        state.sessions.get_mut(&1).unwrap().fall_start_z = Some(0);
        state.sessions.get_mut(&1).unwrap().mount_npc_id = l2_siege_core::rules::WYVERN_NPC_ID;
        out.clear();
        runtime.on_validate_position(&mut state, 1, 500, 750, -150, 0, 0, &mut out);
        assert_eq!(state.sessions[&1].fall_start_z, None);

        state.sessions.get_mut(&1).unwrap().mount_npc_id = 0;
        state.sessions.get_mut(&1).unwrap().fall_start_z = Some(0);
        out.clear();
        assert!(teleport::teleport_to_with_deps(
            &runtime.world_data,
            &runtime.store,
            &mut state,
            1,
            500,
            750,
            -400,
            0,
            false,
            runtime.opts.aoi_radius,
            runtime.opts.show_monster_level,
            &mut out,
        ));
        assert_eq!(state.sessions[&1].fall_start_z, None);

        state.sessions.get_mut(&1).unwrap().fall_start_z = Some(0);
        out.clear();
        super::session::despawn_session_actor(&mut state, &runtime.store, 1, &mut out);
        assert_eq!(state.sessions[&1].fall_start_z, None);
    }

    type TestDropSpec = (u32, u32, u8, u8, u8, u16, u16, f32, f32, i16, u16);

    #[allow(clippy::too_many_arguments)]
    fn build_test_l2g2_rdo1_region(
        rx: u8,
        ry: u8,
        origin_z: i32,
        quads: &[(f32, f32, f32, f32, f32, u8)],
        extra_bvh_tris: &[[[f32; 3]; 3]],
        drops: &[TestDropSpec],
        water_min_raw_z: f32,
        water_max_raw_z: f32,
    ) -> Arc<super::geodata::L2g2Region> {
        let crc32 = |bytes: &[u8]| -> u32 {
            let mut crc = !0u32;
            for &b in bytes {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    crc = if (crc & 1) != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
                }
            }
            !crc
        };
        let wx_f = ((i32::from(rx) - 20) * 32_768) as f32;
        let wy_f = ((i32::from(ry) - 18) * 32_768) as f32;
        let mut verts: Vec<[f32; 3]> = Vec::new();
        let mut idxs: Vec<[u32; 3]> = Vec::new();
        let mut min_b = [f32::INFINITY; 3];
        let mut max_b = [f32::NEG_INFINITY; 3];
        let mut push_tri = |a: [f32; 3], b: [f32; 3], c: [f32; 3]| {
            let base = verts.len() as u32;
            for p in [a, b, c] {
                for k in 0..3 {
                    min_b[k] = min_b[k].min(p[k]);
                    max_b[k] = max_b[k].max(p[k]);
                }
                verts.push(p);
            }
            idxs.push([base, base + 1, base + 2]);
        };
        for &(x0, y0, x1, y1, z, _tag) in quads {
            push_tri([x0, y0, z], [x1, y0, z], [x1, y1, z]);
            push_tri([x0, y0, z], [x1, y1, z], [x0, y1, z]);
        }
        for tri in extra_bvh_tris {
            push_tri(tri[0], tri[1], tri[2]);
        }
        let mut bvh = Vec::new();
        bvh.extend_from_slice(&(verts.len() as u32).to_le_bytes());
        bvh.extend_from_slice(&(idxs.len() as u32).to_le_bytes());
        bvh.extend_from_slice(&1u32.to_le_bytes());
        bvh.extend_from_slice(&(0x02u32 | 0x04u32).to_le_bytes());
        for c in min_b {
            bvh.extend_from_slice(&c.to_le_bytes());
        }
        for c in max_b {
            bvh.extend_from_slice(&c.to_le_bytes());
        }
        bvh.extend_from_slice(&0.0f32.to_le_bytes());
        bvh.extend_from_slice(&0u32.to_le_bytes());
        for v in &verts {
            for c in v {
                bvh.extend_from_slice(&c.to_le_bytes());
            }
        }
        for i in 0..verts.len() as u32 {
            bvh.extend_from_slice(&i.to_le_bytes());
        }
        for c in min_b {
            bvh.extend_from_slice(&c.to_le_bytes());
        }
        for c in max_b {
            bvh.extend_from_slice(&c.to_le_bytes());
        }
        bvh.extend_from_slice(&0u32.to_le_bytes());
        bvh.extend_from_slice(&(idxs.len() as u32).to_le_bytes());

        let cs = 8.0f32;
        let n_quads = quads.len() as u32;
        let mut nm = Vec::new();
        nm.extend_from_slice(b"RNM1");
        nm.extend_from_slice(&[1, rx, ry, 8, 2, 0]);
        nm.extend_from_slice(&20u16.to_le_bytes());
        nm.extend_from_slice(&46u16.to_le_bytes());
        nm.extend_from_slice(&1u16.to_le_bytes());
        nm.extend_from_slice(&(n_quads * 4).to_le_bytes());
        nm.extend_from_slice(&n_quads.to_le_bytes());
        nm.extend_from_slice(&(n_quads * 4).to_le_bytes());
        nm.extend_from_slice(&0u32.to_le_bytes());
        nm.extend_from_slice(&n_quads.to_le_bytes());
        nm.extend_from_slice(&1u32.to_le_bytes());
        nm.extend_from_slice(&1u32.to_le_bytes());
        nm.extend_from_slice(&0u32.to_le_bytes());
        nm.extend_from_slice(&1u32.to_le_bytes());
        for &(x0, y0, x1, y1, z, _tag) in quads {
            let zq = z.round() as i16;
            for (px, py) in [(x0, y0), (x1, y0), (x1, y1), (x0, y1)] {
                let xc = ((px - wx_f) / cs).round() as u16;
                let yc = ((py - wy_f) / cs).round() as u16;
                nm.extend_from_slice(&xc.to_le_bytes());
                nm.extend_from_slice(&yc.to_le_bytes());
                nm.extend_from_slice(&zq.to_le_bytes());
            }
        }
        for i in 0..=n_quads {
            nm.extend_from_slice(&(i * 4).to_le_bytes());
        }
        for i in 0..(n_quads * 4) {
            nm.extend_from_slice(&i.to_le_bytes());
        }
        for _ in 0..(n_quads * 4) {
            nm.extend_from_slice(&u32::MAX.to_le_bytes());
        }
        for &(_x0, _y0, _x1, _y1, _z, tag) in quads {
            nm.extend_from_slice(&[tag, 0, 0, 0]);
        }
        nm.extend_from_slice(&0u32.to_le_bytes());
        nm.extend_from_slice(&n_quads.to_le_bytes());
        for i in 0..n_quads {
            nm.extend_from_slice(&i.to_le_bytes());
        }
        let nm_crc = crc32(&nm);

        let wx = (i32::from(rx) - 20) * 32_768;
        let wy = (i32::from(ry) - 18) * 32_768;
        let mut rwv1 = Vec::new();
        rwv1.extend_from_slice(b"RWV1");
        rwv1.extend_from_slice(&[1u8, rx, ry, 0]);
        rwv1.extend_from_slice(&1u32.to_le_bytes());
        rwv1.extend_from_slice(&0u32.to_le_bytes());
        for v in [wx_f, wy_f, water_min_raw_z, wx_f + 32_768.0, wy_f + 32_768.0, water_max_raw_z] {
            rwv1.extend_from_slice(&v.to_le_bytes());
        }
        rwv1.extend_from_slice(&[0u8, 0, 0, 0]);
        rwv1.extend_from_slice(&water_max_raw_z.to_le_bytes());
        rwv1.extend_from_slice(&0.0f32.to_le_bytes());
        rwv1.extend_from_slice(&0.0f32.to_le_bytes());
        rwv1.extend_from_slice(&4u32.to_le_bytes());
        for [px, py] in [
            [wx_f, wy_f],
            [wx_f + 32_768.0, wy_f],
            [wx_f + 32_768.0, wy_f + 32_768.0],
            [wx_f, wy_f + 32_768.0],
        ] {
            rwv1.extend_from_slice(&px.to_le_bytes());
            rwv1.extend_from_slice(&py.to_le_bytes());
        }

        let mut rdo1 = Vec::new();
        rdo1.extend_from_slice(b"RDO1");
        rdo1.extend_from_slice(&[1u8, 0u8, 0u8, 0u8]);
        rdo1.extend_from_slice(&n_quads.to_le_bytes());
        rdo1.extend_from_slice(&nm_crc.to_le_bytes());
        rdo1.extend_from_slice(&(drops.len() as u32).to_le_bytes());
        rdo1.extend_from_slice(&0u32.to_le_bytes());
        for &(from_p, to_p, edge_idx, kind, flags, t_q16, dh, lx, ly, lz, wd) in drops {
            let lxc = ((lx - wx_f) / cs).round() as u16;
            let lyc = ((ly - wy_f) / cs).round() as u16;
            rdo1.extend_from_slice(&from_p.to_le_bytes());
            rdo1.extend_from_slice(&to_p.to_le_bytes());
            rdo1.extend_from_slice(&[edge_idx, kind, flags, 0]);
            rdo1.extend_from_slice(&t_q16.to_le_bytes());
            rdo1.extend_from_slice(&dh.to_le_bytes());
            rdo1.extend_from_slice(&lxc.to_le_bytes());
            rdo1.extend_from_slice(&lyc.to_le_bytes());
            rdo1.extend_from_slice(&lz.to_le_bytes());
            rdo1.extend_from_slice(&wd.to_le_bytes());
        }

        let sections: Vec<(u16, u16, Vec<u8>)> = if drops.is_empty() {
            vec![(0x0002, 1, bvh), (0x0003, 0, nm), (0x0004, 0, rwv1)]
        } else {
            vec![
                (0x0002, 1, bvh),
                (0x0003, 0, nm),
                (0x0004, 0, rwv1),
                (0x0007, 0, rdo1),
            ]
        };

        let dir_end = 64 + sections.len() * 24;
        let mut cursor = dir_end;
        let mut entries = Vec::new();
        for (kind, flags, payload) in &sections {
            let off = (cursor + 7) & !7;
            entries.push((*kind, *flags, crc32(payload), off as u64, payload.len() as u32));
            cursor = off + payload.len();
        }
        let mut out = vec![0u8; cursor];
        for (e, (_, _, payload)) in entries.iter().zip(sections.iter()) {
            let s = e.3 as usize;
            out[s..s + payload.len()].copy_from_slice(payload);
        }
        let payload_crc = crc32(&out[dir_end..]);
        for (i, e) in entries.iter().enumerate() {
            let p = 64 + i * 24;
            out[p..p + 2].copy_from_slice(&e.0.to_le_bytes());
            out[p + 2..p + 4].copy_from_slice(&e.1.to_le_bytes());
            out[p + 4..p + 8].copy_from_slice(&e.2.to_le_bytes());
            out[p + 8..p + 16].copy_from_slice(&e.3.to_le_bytes());
            out[p + 16..p + 20].copy_from_slice(&e.4.to_le_bytes());
            out[p + 20..p + 24].copy_from_slice(&e.4.to_le_bytes());
        }
        out[0..4].copy_from_slice(b"L2G2");
        out[4..6].copy_from_slice(&1u16.to_le_bytes());
        out[10] = rx;
        out[11] = ry;
        out[14] = 8;
        out[15] = 2;
        out[16..18].copy_from_slice(&4557u16.to_le_bytes());
        out[18..20].copy_from_slice(&46u16.to_le_bytes());
        out[20..22].copy_from_slice(&(entries.len() as u16).to_le_bytes());
        out[28..32].copy_from_slice(&payload_crc.to_le_bytes());
        let total_len = out.len() as u64;
        out[32..40].copy_from_slice(&total_len.to_le_bytes());
        out[40..44].copy_from_slice(&wx.to_le_bytes());
        out[44..48].copy_from_slice(&wy.to_le_bytes());
        out[48..52].copy_from_slice(&origin_z.to_le_bytes());
        out[52..56].copy_from_slice(&1u32.to_le_bytes());
        let hcrc = crc32(&out[0..64]);
        out[24..28].copy_from_slice(&hcrc.to_le_bytes());
        Arc::new(super::geodata::L2g2Region::from_bytes(&out).expect("decode synthetic RDO1 region"))
    }

    #[test]
    fn rdo1_move_stop_validate_consistency_and_400u_20deg_ramp() {
        let (_tmp, runtime, char_id) = setup_magic_shop_l2g2_runtime("rdo1_consistency");
        let pid = char_id as u32;
        let mut state = runtime.state.lock().unwrap();
        let max_hp = 1_000.0_f32;
        // poly 0: x=[16..96], y=[16..168], raw z=0 (srv 26)
        // poly 1: x=[256..336], y=[16..168], raw z=-270 (srv -244) [SlopeSlide d=160u]
        // poly 2: x=[496..576], y=[16..168], raw z=-610 (srv -584) [DamagingDrop d=160u, dh=340u]
        // NO_POLY mid-slope slab at x=[96..256] (outside RNM1)
        let r_with = build_test_l2g2_rdo1_region(
            20,
            18,
            -700,
            &[
                (16.0, 16.0, 96.0, 168.0, 0.0, 1),
                (256.0, 16.0, 336.0, 168.0, -270.0, 1),
                (496.0, 16.0, 576.0, 168.0, -610.0, 1),
            ],
            &[[[96.0, 16.0, 0.0], [256.0, 16.0, -270.0], [256.0, 168.0, -270.0]]],
            &[
                (0, 1, 1, 0, 0, 16_384, 270, 256.0, 96.0, -270, 0),
                (1, 2, 1, 2, 0, 32_768, 340, 496.0, 96.0, -610, 0),
            ],
            -4_780.0,
            -4_680.0,
        );
        let r_no_rdo1 = build_test_l2g2_rdo1_region(
            20,
            18,
            -700,
            &[
                (16.0, 16.0, 96.0, 168.0, 0.0, 1),
                (256.0, 16.0, 336.0, 168.0, -270.0, 1),
            ],
            &[],
            &[],
            -4_780.0,
            -4_680.0,
        );

        let reset = |st: &mut WorldState, x: i32, y: i32, z: i32| {
            let _ = st.hot_world.set_vitals(pid, max_hp, max_hp, 100.0, 100.0, 0.0, 0.0);
            let _ = st.hot_world.set_position(pid, x as f32, y as f32, z as f32);
            let _ = st.hot_world.stop_movement(pid);
            if let Some(s) = st.sessions.get_mut(&1) {
                s.pending_appear = None;
                s.teleport_pending_until_ms = 0;
                s.falling_until_ms = 0;
                s.fall_start_z = None;
                s.in_water = false;
                s.liquid_status = l2_geodata_core::LiquidStatus::Dry;
                s.mount_npc_id = 0;
            }
        };

        // 1. Without RDO1: Move clamps at poly 0 rim (x <= 96, never reaches poly 1),
        //    and ValidatePosition refuses the NO_POLY jump poly 0 -> poly 1.
        state.geodata.register_test_l2g2_region(20, 18, r_no_rdo1);
        reset(&mut state, 48, 96, 26);
        let mut out = Vec::new();
        let moved_no_rdo1 = start_player_move_to(&mut state, 1, 288, 96, -244, &[], &mut out);
        if moved_no_rdo1 {
            let d = state.hot_world.get_entity(pid).unwrap();
            assert!(
                d.dest_x <= 104.0 && d.dest_z >= 20.0,
                "without RDO1, move must clamp at rim, got ({},{},{})",
                d.dest_x,
                d.dest_y,
                d.dest_z
            );
        }
        let _ = state.hot_world.stop_movement(pid);
        out.clear();
        runtime.on_validate_position(&mut state, 1, 288, 96, -244, 0, 0, &mut out);
        let p = state.hot_world.get_entity(pid).unwrap();
        assert_eq!((p.x as i32, p.y as i32, p.z as i32), (48, 96, 26));

        // 2. With RDO1: Move to mid-slope NO_POLY B snaps to poly 1, 0 dmg; StopMove accepted;
        //    reverse Move/ValidatePosition uphill poly 1 -> poly 0 strictly rejected!
        state.geodata.register_test_l2g2_region(20, 18, r_with);
        reset(&mut state, 48, 96, 26);
        out.clear();
        assert!(start_player_move_to(&mut state, 1, 140, 96, -40, &[], &mut out));
        let p_dest = state.hot_world.get_entity(pid).unwrap();
        assert!(p_dest.dest_x >= 255.0 && p_dest.dest_z <= -243.0, "expected snap to poly 1, got ({},{},{})", p_dest.dest_x, p_dest.dest_y, p_dest.dest_z);
        out.clear();
        runtime.on_stop_move(&mut state, 1, 288, 96, -244, 0, &mut out);
        let p_after = state.hot_world.get_entity(pid).unwrap();
        assert_eq!((p_after.x as i32, p_after.z as i32), (288, -244));
        assert_eq!(p_after.hp, max_hp);

        out.clear();
        let moved_up = start_player_move_to(&mut state, 1, 48, 96, 26, &[], &mut out);
        if moved_up {
            let d = state.hot_world.get_entity(pid).unwrap();
            assert!(
                d.dest_x >= 248.0 && d.dest_z <= -236.0,
                "uphill move must stay clamped below rim, got ({},{},{})",
                d.dest_x,
                d.dest_y,
                d.dest_z
            );
        }
        let _ = state.hot_world.stop_movement(pid);
        out.clear();
        runtime.on_validate_position(&mut state, 1, 48, 96, 26, 0, 0, &mut out);
        let p_blocked = state.hot_world.get_entity(pid).unwrap();
        assert_eq!((p_blocked.x as i32, p_blocked.z as i32), (288, -244));

        // 3. Dry DamagingDrop poly 1 -> poly 2 (340u > 333u) deals fall damage + msg 296.
        out.clear();
        assert!(start_player_move_to(&mut state, 1, 528, 96, -584, &[], &mut out));
        out.clear();
        runtime.on_validate_position(&mut state, 1, 528, 96, -584, 0, 0, &mut out);
        let p_dmg = state.hot_world.get_entity(pid).unwrap();
        assert_eq!(p_dmg.hp, max_hp - 340.0);
        assert_eq!(console_int_messages_in(&out, 1), vec![(296, vec![340])]);

        // 4. Walking down a 400u 20-deg ramp (dx ~ 1099u, dz = -400u in 20 steps of 20u) = 0 dmg.
        let mut ramp_quads = Vec::new();
        for i in 0..20 {
            let x0 = 16.0 + i as f32 * 56.0;
            let x1 = x0 + 56.0;
            let z = -(i as f32 * 20.0);
            ramp_quads.push((x0, 200.0, x1, 264.0, z, 1u8));
        }
        let ramp_region = build_test_l2g2_rdo1_region(
            20,
            18,
            -600,
            &ramp_quads,
            &[],
            &[],
            -4_780.0,
            -4_680.0,
        );
        state.geodata.register_test_l2g2_region(20, 18, ramp_region);
        reset(&mut state, 40, 232, 26);
        for i in 1..20 {
            let x = 40 + i * 56;
            let z = 26 - i * 20;
            out.clear();
            runtime.on_validate_position(&mut state, 1, x, 232, z, 0, 0, &mut out);
            assert_eq!(state.sessions[&1].fall_start_z, None);
            assert_eq!(state.hot_world.get_entity(pid).unwrap().hp, max_hp);
            assert!(console_int_messages_in(&out, 1).is_empty());
        }
    }

    #[test]
    fn pilot_v6_real_sites_when_fixture_env_set() {
        let Ok(fixture) = std::env::var("L2G2_PILOT_V6_FIXTURE") else {
            return;
        };
        let bytes = std::fs::read(&fixture).expect("read L2G2_PILOT_V6_FIXTURE");
        let region = Arc::new(
            super::geodata::L2g2Region::from_bytes(&bytes).expect("decode pilot-v6 17_25.l2g2"),
        );
        let (_tmp, runtime, char_id) = setup_magic_shop_l2g2_runtime("pilot_v6_real_sites");
        let pid = char_id as u32;
        let mut state = runtime.state.lock().unwrap();
        state.geodata.register_test_l2g2_region(17, 25, region);
        let max_hp = 1_000.0_f32;
        let reset = |st: &mut WorldState, x: i32, y: i32, z: i32| {
            let _ = st.hot_world.set_vitals(pid, max_hp, max_hp, 100.0, 100.0, 0.0, 0.0);
            let _ = st.hot_world.set_position(pid, x as f32, y as f32, z as f32);
            let _ = st.hot_world.stop_movement(pid);
            if let Some(s) = st.sessions.get_mut(&1) {
                s.pending_appear = None;
                s.teleport_pending_until_ms = 0;
                s.falling_until_ms = 0;
                s.fall_start_z = None;
                s.in_water = false;
                s.liquid_status = l2_geodata_core::LiquidStatus::Dry;
                s.mount_npc_id = 0;
            }
        };

        // Site 1: A -> #991, A -> B (mid-slope NO_POLY) slide cleanly with 0 dmg; B -> A & #991 -> #1800 blocked.
        reset(&mut state, -96_110, 257_731, -3_296);
        let mut out = Vec::new();
        assert!(start_player_move_to(&mut state, 1, -96_302, 257_723, -3_571, &[], &mut out));
        out.clear();
        assert!(start_player_move_to(&mut state, 1, -96_155, 257_730, -3_357, &[], &mut out));
        let dest_b = state.hot_world.get_entity(pid).unwrap();
        assert!(dest_b.dest_x <= -96_250.0 && dest_b.dest_z <= -3_540.0, "expected B snap to #991, got ({},{},{})", dest_b.dest_x, dest_b.dest_y, dest_b.dest_z);
        out.clear();
        runtime.on_validate_position(&mut state, 1, dest_b.dest_x as i32, dest_b.dest_y as i32, dest_b.dest_z as i32, 0, 0, &mut out);
        assert_eq!(state.hot_world.get_entity(pid).unwrap().hp, max_hp);

        out.clear();
        assert!(!start_player_move_to(&mut state, 1, -96_110, 257_731, -3_296, &[], &mut out));
        out.clear();
        runtime.on_validate_position(&mut state, 1, -96_110, 257_731, -3_296, 0, 0, &mut out);
        assert!(state.hot_world.get_entity(pid).unwrap().x <= -96_250.0);

        reset(&mut state, -96_155, 257_730, -3_357);
        out.clear();
        assert!(!start_player_move_to(&mut state, 1, -96_110, 257_731, -3_296, &[], &mut out));

        // Site 3: poly#2555 -> #2547 dry DamagingDrop (>333u) deals fall damage + msg 296.
        reset(&mut state, -94_616, 258_124, -3_295);
        out.clear();
        assert!(start_player_move_to(&mut state, 1, -94_440, 258_128, -3_631, &[], &mut out));
        out.clear();
        runtime.on_validate_position(&mut state, 1, -94_440, 258_128, -3_631, 0, 0, &mut out);
        assert!(state.hot_world.get_entity(pid).unwrap().hp < max_hp);
        assert!(!console_int_messages_in(&out, 1).is_empty());

        // Site 4: WA (tri#155676 NO_POLY) -> WB (poly#4753 RWV1 depth 76u) passes with 0 dmg; WB -> WA blocked.
        reset(&mut state, -90_816, 246_570, -3_720);
        out.clear();
        assert!(start_player_move_to(&mut state, 1, -90_818, 246_454, -3_754, &[], &mut out));
        out.clear();
        runtime.on_validate_position(&mut state, 1, -90_818, 246_454, -3_754, 0, 0, &mut out);
        assert_eq!(state.hot_world.get_entity(pid).unwrap().hp, max_hp);
        assert!(state.sessions[&1].in_water);

        out.clear();
        assert!(!start_player_move_to(&mut state, 1, -90_816, 246_570, -3_720, &[], &mut out));
    }
}
