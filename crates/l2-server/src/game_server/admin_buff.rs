//! Single-status Admin Buff toggle (`bypass -h admin-toggle-buff`, `.adminbuff`).
//!
//! Represented as a dedicated session flag (`ConnSession::admin_buff_active`)
//! rather than a `session.effects` slot so it never consumes a buff slot,
//! cannot displace or be displaced by player buffs (including Haste `1086`),
//! is immune to buff-slot eviction, `Cancel`, `Bane`, `Negate`, `Cleanse`,
//! and `AbnormalStatusUpdate` circular overwrite, and always displays as
//! exactly one protected icon: stock C4 skill `7029` level `4` (`Super Haste`).
//!
//! Lifecycle matches existing in-memory GM session flags (`gm_duty`,
//! `active_admin_panel`): not persisted in SQLite, cleared on logout,
//! initialized `false` on `EnterWorld`, and cleared on player death so no
//! stale icon or stuck stats can survive death or relog.

use std::sync::{Arc, Mutex};

use l2_c4_protocol::game_responses::{encode_action_failed, encode_speak};
use l2_c4_rules_core::{MAX_CAST_SPD, MAX_CRIT_RATE, MAX_MAGIC_CRIT_PERMILLE, MAX_PATK_SPD};
use l2_hot_combat_core::{calc_atk_spd_multiplier, PlayerCombatStats};
use l2_hot_world_core::FLAG_ALIVE;
use l2_sim_clock::SimClock;

use crate::data_loader::LoadedWorldData;
use crate::persistence::WorldStore;

use super::admin::load_admin_html_live;
use super::effects::refresh_player_after_effect_change_with_restore;
use super::npc_dialog::send_npc_html;
use super::{queue_send, ConnPhase, GameRuntime, OutboundCmd, WorldState, CHAT_ALL};

/// Stock C4 GM skill displayed as the single Admin Buff client icon (`Super Haste`).
pub(super) const ADMIN_BUFF_SKILL_ID: u32 = 7029;
pub(super) const ADMIN_BUFF_SKILL_LEVEL: i32 = 4;
/// Matches the toggle duration convention in `effects::collect_packet_effect_triples`.
pub(super) const ADMIN_BUFF_DURATION_SEC: i32 = i32::MAX;

/// Bypass action and dot-command matching existing `admin.rs` / `interaction.rs` conventions.
pub(super) const ADMIN_BUFF_BYPASS: &str = "admin-toggle-buff";
pub(super) const ADMIN_BUFF_COMMAND: &str = ".adminbuff";
pub(super) const ADMIN_BOT_BUFF_BYPASS: &str = "admin-toggle-bot-buff";
pub(super) const ADMIN_BOT_BUFF_COMMAND: &str = ".botadminbuff";

/// Placeholders in `data/Html/Admin/main.html` replaced when rendering the panel.
pub(super) const ADMIN_BUFF_STATE_TOKEN: &str = "%ADMIN_BUFF_STATE%";
pub(super) const ADMIN_BUFF_COLOR_TOKEN: &str = "%ADMIN_BUFF_COLOR%";
pub(super) const ADMIN_BOT_BUFF_STATE_TOKEN: &str = "%ADMIN_BOT_BUFF_STATE%";
pub(super) const ADMIN_BOT_BUFF_COLOR_TOKEN: &str = "%ADMIN_BOT_BUFF_COLOR%";
pub(super) const ADMIN_BUFF_STATE_ON: &str = "ON";
pub(super) const ADMIN_BUFF_STATE_OFF: &str = "OFF";
pub(super) const ADMIN_BUFF_COLOR_ON: &str = "00FF00";
pub(super) const ADMIN_BUFF_COLOR_OFF: &str = "FF6666";

/// Admin Buff movement speed (bypasses the canonical 250 C4 run cap strictly while
/// `admin_buff_active` is true; equal run/walk/swim keeps `swim_wire == active_base`
/// with zero rounding loss and leaves >1.0s headroom inside the 512u validation tolerance).
/// Combat attack and cast speeds remain within canonical C4 ceilings.
pub(super) const ADMIN_BUFF_RUN_SPEED: i32 = 500;
pub(super) const ADMIN_BUFF_WALK_SPEED: i32 = 500;
pub(super) const ADMIN_BUFF_SWIM_SPEED: i32 = 500;
pub(super) const ADMIN_BUFF_ATK_SPD: i32 = MAX_PATK_SPD;
pub(super) const ADMIN_BUFF_CAST_SPD: i32 = MAX_CAST_SPD;

/// Hard finite upper bound for boosted stats/vitals (exact in `f32`, `f64`, `i32`, and `u32`).
pub(super) const ADMIN_BUFF_STAT_CAP: f64 = 10_000_000.0;
pub(super) const ADMIN_BUFF_ACC_EVA_CAP: f64 = 10_000.0;
pub(super) const ADMIN_BUFF_CRIT_DMG_CAP: f64 = 100.0;

/// Offensive stat floors while Admin Buff is active.
pub(super) const ADMIN_BUFF_P_ATK: f64 = 50_000.0;
pub(super) const ADMIN_BUFF_M_ATK: f64 = 50_000.0;
pub(super) const ADMIN_BUFF_CRIT_RATE: f64 = MAX_CRIT_RATE as f64;
pub(super) const ADMIN_BUFF_CRIT_DAMAGE_MUL: f64 = 3.0;
pub(super) const ADMIN_BUFF_M_CRIT_RATE_MUL: f64 = 3.0;
pub(super) const ADMIN_BUFF_M_CRIT_RATE_ADD: f64 = MAX_MAGIC_CRIT_PERMILLE as f64;
pub(super) const ADMIN_BUFF_ACCURACY: f64 = 500.0;
pub(super) const ADMIN_BUFF_EVASION: f64 = 500.0;

/// Survivability stat floors while Admin Buff is active (all exact integers in `f32`).
pub(super) const ADMIN_BUFF_MAX_HP: f64 = 1_000_000.0;
pub(super) const ADMIN_BUFF_MAX_MP: f64 = 500_000.0;
pub(super) const ADMIN_BUFF_MAX_CP: f64 = 500_000.0;
pub(super) const ADMIN_BUFF_P_DEF: f64 = 100_000.0;
pub(super) const ADMIN_BUFF_M_DEF: f64 = 100_000.0;
pub(super) const ADMIN_BUFF_HP_REGEN_PER_S: f64 = 50_000.0;
pub(super) const ADMIN_BUFF_MP_REGEN_PER_S: f64 = 50_000.0;
pub(super) const ADMIN_BUFF_CP_REGEN_PER_S: f64 = 50_000.0;

/// Incoming hit damage reduction (99% reduction, >= 1 for positive hits so combat stays observable).
pub(super) const ADMIN_BUFF_INCOMING_DAMAGE_MUL: f64 = 0.01;
pub(super) const ADMIN_BUFF_MAX_INCOMING_HIT: f64 = 1_000.0;

#[inline]
fn boost_floor_clamped(baseline: f64, floor: f64, cap: f64) -> f64 {
    if !baseline.is_finite() || baseline < 0.0 {
        return floor.min(cap);
    }
    baseline.max(floor).clamp(floor.min(cap), cap)
}

/// Applies Admin Buff HP/MP/CP regeneration floors with explicit finite bounds.
#[inline]
pub(super) fn apply_admin_buff_regen(
    hp_regen_per_s: f64,
    mp_regen_per_s: f64,
    cp_regen_per_s: f64,
) -> (f64, f64, f64) {
    (
        boost_floor_clamped(hp_regen_per_s, ADMIN_BUFF_HP_REGEN_PER_S, ADMIN_BUFF_STAT_CAP),
        boost_floor_clamped(mp_regen_per_s, ADMIN_BUFF_MP_REGEN_PER_S, ADMIN_BUFF_STAT_CAP),
        boost_floor_clamped(cp_regen_per_s, ADMIN_BUFF_CP_REGEN_PER_S, ADMIN_BUFF_STAT_CAP),
    )
}

/// Applies Admin Buff max HP/MP/CP floors with explicit finite bounds.
#[inline]
pub(super) fn apply_admin_buff_vitals(
    max_hp: f64,
    max_mp: f64,
    max_cp: f64,
) -> (f64, f64, f64) {
    (
        boost_floor_clamped(max_hp, ADMIN_BUFF_MAX_HP, ADMIN_BUFF_STAT_CAP),
        boost_floor_clamped(max_mp, ADMIN_BUFF_MAX_MP, ADMIN_BUFF_STAT_CAP),
        boost_floor_clamped(max_cp, ADMIN_BUFF_MAX_CP, ADMIN_BUFF_STAT_CAP),
    )
}

/// Applies Admin Buff combat overrides within safe C4 caps and sets lifted movement speeds.
pub(super) fn apply_admin_buff_combat_stats(combat: &mut PlayerCombatStats, tmpl_atk_spd: f64) {
    combat.p_atk = boost_floor_clamped(combat.p_atk, ADMIN_BUFF_P_ATK, ADMIN_BUFF_STAT_CAP);
    combat.m_atk = boost_floor_clamped(combat.m_atk, ADMIN_BUFF_M_ATK, ADMIN_BUFF_STAT_CAP);
    combat.p_def = boost_floor_clamped(combat.p_def, ADMIN_BUFF_P_DEF, ADMIN_BUFF_STAT_CAP);
    combat.m_def = boost_floor_clamped(combat.m_def, ADMIN_BUFF_M_DEF, ADMIN_BUFF_STAT_CAP);
    combat.accur = boost_floor_clamped(combat.accur, ADMIN_BUFF_ACCURACY, ADMIN_BUFF_ACC_EVA_CAP);
    combat.evasion = boost_floor_clamped(combat.evasion, ADMIN_BUFF_EVASION, ADMIN_BUFF_ACC_EVA_CAP);
    combat.crit_rate =
        boost_floor_clamped(combat.crit_rate, ADMIN_BUFF_CRIT_RATE, MAX_CRIT_RATE as f64);
    combat.crit_damage_mul = boost_floor_clamped(
        combat.crit_damage_mul,
        ADMIN_BUFF_CRIT_DAMAGE_MUL,
        ADMIN_BUFF_CRIT_DMG_CAP,
    );
    combat.m_crit_rate_mul = boost_floor_clamped(
        combat.m_crit_rate_mul,
        ADMIN_BUFF_M_CRIT_RATE_MUL,
        ADMIN_BUFF_CRIT_DMG_CAP,
    );
    combat.m_crit_rate_add = boost_floor_clamped(
        combat.m_crit_rate_add,
        ADMIN_BUFF_M_CRIT_RATE_ADD,
        MAX_MAGIC_CRIT_PERMILLE as f64,
    );
    combat.atk_spd = ADMIN_BUFF_ATK_SPD;
    combat.cast_spd = ADMIN_BUFF_CAST_SPD;
    combat.walk_speed = ADMIN_BUFF_WALK_SPEED;
    combat.walk_speed_raw = f64::from(ADMIN_BUFF_WALK_SPEED);
    combat.run_speed = ADMIN_BUFF_RUN_SPEED;
    combat.run_speed_raw = f64::from(ADMIN_BUFF_RUN_SPEED);
    combat.swim_speed = ADMIN_BUFF_SWIM_SPEED;
    let base_atk_spd = if tmpl_atk_spd.is_finite() && tmpl_atk_spd > 0.0 {
        tmpl_atk_spd
    } else {
        300.0
    };
    let atk_mult = calc_atk_spd_multiplier(base_atk_spd, f64::from(combat.atk_spd));
    combat.atk_spd_mult = if atk_mult.is_finite() && atk_mult > 0.0 {
        atk_mult
    } else {
        1.0
    };
}

/// Scales incoming combat damage while Admin Buff is active so mobs and raid bosses
/// deal tiny finite damage (`>= 1` for positive hits) without overflow or NaN.
#[inline]
pub(super) fn mitigate_incoming_damage(raw_dmg: f32) -> f32 {
    if !raw_dmg.is_finite() || raw_dmg <= 0.0 {
        return 0.0;
    }
    let scaled = (f64::from(raw_dmg) * ADMIN_BUFF_INCOMING_DAMAGE_MUL).floor();
    scaled.clamp(1.0, ADMIN_BUFF_MAX_INCOMING_HIT) as f32
}

/// Returns `true` when world position `(x, y)` falls inside the optional
/// geodata region filter (`rx_ry`, e.g. `17_25`). `None` matches all regions.
#[cfg_attr(not(feature = "bots"), allow(dead_code))]
#[inline]
pub(super) fn pos_in_bot_buff_region(region: Option<(i32, i32)>, x: f64, y: f64) -> bool {
    let Some((rx, ry)) = region else {
        return true;
    };
    if !x.is_finite() || !y.is_finite() {
        return false;
    }
    let min_i32 = f64::from(i32::MIN);
    let max_i32 = f64::from(i32::MAX);
    let fx = x.floor();
    let fy = y.floor();
    if !(min_i32..=max_i32).contains(&fx) || !(min_i32..=max_i32).contains(&fy) {
        return false;
    }
    l2_geodata_core::region_x_of(fx as i32) == rx
        && l2_geodata_core::region_y_of(fy as i32) == ry
}

/// Returns `true` when Bot Admin Buff is enabled globally and `(x, y)` matches
/// the configured `adminBuffBotsRegion` filter (if any).
#[cfg_attr(not(feature = "bots"), allow(dead_code))]
#[inline]
pub(super) fn admin_buff_bots_active_at(state: &WorldState, x: f64, y: f64) -> bool {
    state.sim.admin_buff_bots
        && pos_in_bot_buff_region(state.sim.config.bot_population.admin_buff_bots_region, x, y)
}

/// Replaces Admin Buff and Bot Admin Buff state/color tokens inside `Admin/main.html`
/// without mutating the raw cached file returned by `load_admin_html_live`.
pub(super) fn render_admin_main_html(
    raw_html: &str,
    admin_buff_active: bool,
    admin_buff_bots_active: bool,
) -> String {
    let (state_text, color) = if admin_buff_active {
        (ADMIN_BUFF_STATE_ON, ADMIN_BUFF_COLOR_ON)
    } else {
        (ADMIN_BUFF_STATE_OFF, ADMIN_BUFF_COLOR_OFF)
    };
    let (bot_state_text, bot_color) = if admin_buff_bots_active {
        (ADMIN_BUFF_STATE_ON, ADMIN_BUFF_COLOR_ON)
    } else {
        (ADMIN_BUFF_STATE_OFF, ADMIN_BUFF_COLOR_OFF)
    };
    raw_html
        .replace(ADMIN_BUFF_STATE_TOKEN, state_text)
        .replace(ADMIN_BUFF_COLOR_TOKEN, color)
        .replace(ADMIN_BOT_BUFF_STATE_TOKEN, bot_state_text)
        .replace(ADMIN_BOT_BUFF_COLOR_TOKEN, bot_color)
}

/// Shared toggle flow for `bypass -h admin-toggle-buff` and `.adminbuff`.
///
/// Authorization matches `admin-gm-duty` / `petition-gm`: requires an in-world
/// session with either an open `.admin` panel (`active_admin_panel`) or active
/// GM duty (`gm_duty`). Non-GM callers and malformed/extra arguments are denied
/// cleanly with `ActionFailed`.
fn toggle_admin_buff(
    world_data: &LoadedWorldData,
    store: &Arc<Mutex<WorldStore>>,
    state: &mut WorldState,
    conn_id: u64,
    refresh_panel_html: bool,
    outbound: &mut Vec<OutboundCmd>,
) {
    let Some((char_id, actor_name, authorized, was_active, panel_open)) =
        state.sessions.get(&conn_id).and_then(|s| {
            if s.phase != ConnPhase::InWorld {
                return None;
            }
            let actor = s.actor.as_ref()?;
            Some((
                actor.char_id,
                actor.name.clone(),
                s.active_admin_panel || s.gm_duty,
                s.admin_buff_active,
                s.active_admin_panel,
            ))
        })
    else {
        return;
    };
    if !authorized {
        queue_send(&mut state.sessions, conn_id, &encode_action_failed(), outbound);
        return;
    }

    let is_alive = state
        .hot_world
        .get_entity(char_id as u32)
        .is_some_and(|snap| (snap.flags & FLAG_ALIVE) != 0);
    let enable = !was_active;
    if enable && !is_alive {
        queue_send(&mut state.sessions, conn_id, &encode_action_failed(), outbound);
        return;
    }

    if let Some(session) = state.sessions.get_mut(&conn_id) {
        session.admin_buff_active = enable;
    }

    let now_ms = state.wall_clock.now_ms();
    refresh_player_after_effect_change_with_restore(
        world_data, store, state, conn_id, now_ms, true, enable, outbound,
    );

    if refresh_panel_html && panel_open {
        let raw_html = load_admin_html_live(&state.sim.config.data_dir, world_data, "Admin/main")
            .unwrap_or(std::borrow::Cow::Borrowed(
                "<html><body>Admin panel unavailable.</body></html>",
            ));
        let rendered = render_admin_main_html(&raw_html, enable, state.sim.admin_buff_bots);
        send_npc_html(&mut state.sessions, conn_id, char_id as u32, &rendered, outbound);
    }

    let notice = if enable {
        "Admin Buff: ON (Super Haste Lv4)."
    } else {
        "Admin Buff: OFF (baseline stats restored)."
    };
    let speak = encode_speak(char_id as i32, CHAT_ALL, &actor_name, notice);
    queue_send(&mut state.sessions, conn_id, &speak, outbound);
}

/// Handles `bypass -h admin-toggle-buff` (no arguments allowed).
pub(super) fn handle_bypass_admin_toggle_buff(
    runtime: &GameRuntime,
    state: &mut WorldState,
    conn_id: u64,
    parts: &[&str],
    outbound: &mut Vec<OutboundCmd>,
) {
    if parts.len() != 1 || parts.first().copied() != Some(ADMIN_BUFF_BYPASS) {
        queue_send(&mut state.sessions, conn_id, &encode_action_failed(), outbound);
        return;
    }
    toggle_admin_buff(
        &runtime.world_data,
        &runtime.store,
        state,
        conn_id,
        true,
        outbound,
    );
}

/// Handles the `.adminbuff` dot-command (no arguments allowed).
pub(super) fn handle_command_admin_buff(
    world_data: &LoadedWorldData,
    store: &Arc<Mutex<WorldStore>>,
    state: &mut WorldState,
    conn_id: u64,
    raw_text: &str,
    outbound: &mut Vec<OutboundCmd>,
) {
    if raw_text != ADMIN_BUFF_COMMAND {
        queue_send(&mut state.sessions, conn_id, &encode_action_failed(), outbound);
        return;
    }
    toggle_admin_buff(world_data, store, state, conn_id, false, outbound);
}

/// Shared toggle flow for `bypass -h admin-toggle-bot-buff` and `.botadminbuff [on|off]`.
///
/// Authorization matches `.adminbuff`: requires an in-world session with either an
/// open `.admin` panel (`active_admin_panel`) or active GM duty (`gm_duty`).
/// The caller does not need to be alive because the toggle only affects player-bots.
fn toggle_admin_buff_bots(
    world_data: &LoadedWorldData,
    store: &Arc<Mutex<WorldStore>>,
    state: &mut WorldState,
    conn_id: u64,
    requested: Option<bool>,
    refresh_panel_html: bool,
    outbound: &mut Vec<OutboundCmd>,
) {
    let Some((char_id, actor_name, authorized, was_active, panel_open)) =
        state.sessions.get(&conn_id).and_then(|s| {
            if s.phase != ConnPhase::InWorld {
                return None;
            }
            let actor = s.actor.as_ref()?;
            Some((
                actor.char_id,
                actor.name.clone(),
                s.active_admin_panel || s.gm_duty,
                state.sim.admin_buff_bots,
                s.active_admin_panel,
            ))
        })
    else {
        return;
    };
    if !authorized {
        queue_send(&mut state.sessions, conn_id, &encode_action_failed(), outbound);
        return;
    }

    #[cfg(not(feature = "bots"))]
    {
        let _ = (store, requested, was_active);
        state.sim.admin_buff_bots = false;
        queue_send(&mut state.sessions, conn_id, &encode_action_failed(), outbound);
        if refresh_panel_html && panel_open {
            let raw_html =
                load_admin_html_live(&state.sim.config.data_dir, world_data, "Admin/main")
                    .unwrap_or(std::borrow::Cow::Borrowed(
                        "<html><body>Admin panel unavailable.</body></html>",
                    ));
            let admin_buff_active = state
                .sessions
                .get(&conn_id)
                .is_some_and(|s| s.admin_buff_active);
            let rendered = render_admin_main_html(&raw_html, admin_buff_active, false);
            send_npc_html(&mut state.sessions, conn_id, char_id as u32, &rendered, outbound);
        }
        let speak = encode_speak(
            char_id as i32,
            CHAT_ALL,
            &actor_name,
            "Bot Admin Buff unavailable (bots feature disabled).",
        );
        queue_send(&mut state.sessions, conn_id, &speak, outbound);
        return;
    }

    #[cfg(feature = "bots")]
    {
        let enable = requested.unwrap_or(!was_active);
        state.sim.admin_buff_bots = enable;
        let affected = super::bots::sync_admin_buff_bots(world_data, store, state, outbound);

        if refresh_panel_html && panel_open {
            let raw_html =
                load_admin_html_live(&state.sim.config.data_dir, world_data, "Admin/main")
                    .unwrap_or(std::borrow::Cow::Borrowed(
                        "<html><body>Admin panel unavailable.</body></html>",
                    ));
            let admin_buff_active = state
                .sessions
                .get(&conn_id)
                .is_some_and(|s| s.admin_buff_active);
            let rendered = render_admin_main_html(&raw_html, admin_buff_active, enable);
            send_npc_html(&mut state.sessions, conn_id, char_id as u32, &rendered, outbound);
        }

        let scope = match state.sim.config.bot_population.admin_buff_bots_region {
            Some((rx, ry)) => format!("region {rx}_{ry}"),
            None => "all regions".to_string(),
        };
        let notice = if enable {
            format!("Bot Admin Buff: ON ({scope}, {affected} bot(s) updated).")
        } else {
            format!("Bot Admin Buff: OFF ({scope}, {affected} bot(s) reverted).")
        };
        let speak = encode_speak(char_id as i32, CHAT_ALL, &actor_name, &notice);
        queue_send(&mut state.sessions, conn_id, &speak, outbound);
    }
}

/// Handles `bypass -h admin-toggle-bot-buff` (no arguments allowed).
pub(super) fn handle_bypass_admin_toggle_bot_buff(
    runtime: &GameRuntime,
    state: &mut WorldState,
    conn_id: u64,
    parts: &[&str],
    outbound: &mut Vec<OutboundCmd>,
) {
    if parts.len() != 1 || parts.first().copied() != Some(ADMIN_BOT_BUFF_BYPASS) {
        queue_send(&mut state.sessions, conn_id, &encode_action_failed(), outbound);
        return;
    }
    toggle_admin_buff_bots(
        &runtime.world_data,
        &runtime.store,
        state,
        conn_id,
        None,
        true,
        outbound,
    );
}

/// Handles `.botadminbuff`, `.botadminbuff on`, and `.botadminbuff off`.
pub(super) fn handle_command_admin_buff_bots(
    world_data: &LoadedWorldData,
    store: &Arc<Mutex<WorldStore>>,
    state: &mut WorldState,
    conn_id: u64,
    raw_text: &str,
    outbound: &mut Vec<OutboundCmd>,
) {
    let requested = match raw_text {
        ADMIN_BOT_BUFF_COMMAND => None,
        ".botadminbuff on" => Some(true),
        ".botadminbuff off" => Some(false),
        _ => {
            queue_send(&mut state.sessions, conn_id, &encode_action_failed(), outbound);
            return;
        }
    };
    toggle_admin_buff_bots(world_data, store, state, conn_id, requested, false, outbound);
}

#[cfg(test)]
mod tests {
    use super::*;
    use l2_c4_protocol::PacketReader;
    use l2_c4_rules_core::MAX_RUN_SPD;
    use l2_hot_combat_core::{EffectKind, SELF_PACKET_LIMIT};

    use super::super::admin::tests::{setup_runtime, spawn_player};
    use super::super::admin::{build_admin_buff_effect, open_admin_panel};
    use super::super::combat::apply_damage_to_player;
    use super::super::effects::{
        apply_to_store_with_limits, build_abnormal_status_update_packet_with_admin_buff,
        collect_packet_effect_triples_with_admin_buff, ActiveEffect,
    };
    use super::super::session::despawn_session_actor;
    use super::super::unframe_body;

    fn packets_for(outbound: &[OutboundCmd], target_conn: u64) -> Vec<Vec<u8>> {
        outbound
            .iter()
            .filter_map(|cmd| match cmd {
                OutboundCmd::Send(cid, frame) if *cid == target_conn => {
                    unframe_body(frame).ok().map(|b| b.to_vec())
                }
                _ => None,
            })
            .collect()
    }

    fn decode_abnormal_entries(pkt: &[u8]) -> Vec<(i32, i16, i32)> {
        assert_eq!(pkt.first().copied(), Some(0x7f), "expected AbnormalStatusUpdate 0x7f");
        let mut r = PacketReader::new(pkt);
        let count = r.read_h().expect("count") as usize;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let id = r.read_d().expect("skill id");
            let lv = r.read_h().expect("skill lv");
            let dur = r.read_d().expect("duration");
            out.push((id, lv, dur));
        }
        out
    }

    fn decode_npc_html(pkt: &[u8]) -> String {
        assert_eq!(pkt.first().copied(), Some(0x0f), "expected NpcHtmlMessage 0x0f");
        let mut r = PacketReader::new(pkt);
        let _oid = r.read_d().expect("oid");
        r.read_s().expect("html")
    }

    fn decode_user_info_movement(pkt: &[u8]) -> (i32, i32, i32, i32, f64) {
        assert_eq!(pkt.first().copied(), Some(0x04), "expected UserInfo 0x04");
        let mut r = PacketReader::new(pkt);
        for _ in 0..5 {
            let _ = r.read_d().expect("loc/boat/char_id");
        }
        let _ = r.read_s().expect("name");
        for _ in 0..16 {
            let _ = r.read_d().expect("race..sp");
        }
        let _ = r.read_d().expect("cur_load");
        let _ = r.read_d().expect("max_load");
        let _ = r.read_d().expect("0x28");
        for _ in 0..32 {
            let _ = r.read_d().expect("paperdoll");
        }
        for _ in 0..12 {
            let _ = r.read_d().expect("p_atk..karma");
        }
        let run = r.read_d().expect("run");
        let walk = r.read_d().expect("walk");
        let swim_run = r.read_d().expect("swim_run");
        let swim_walk = r.read_d().expect("swim_walk");
        for _ in 0..4 {
            let _ = r.read_d().expect("fl/fly speeds");
        }
        let move_mult = r.read_f().expect("move_mult");
        (run, walk, swim_run, swim_walk, move_mult)
    }

    fn decode_char_info_movement(pkt: &[u8]) -> (i32, i32, i32, i32, f64) {
        assert_eq!(pkt.first().copied(), Some(0x03), "expected CharInfo 0x03");
        let mut r = PacketReader::new(pkt);
        for _ in 0..5 {
            let _ = r.read_d().expect("loc/boat/actor_id");
        }
        let _ = r.read_s().expect("name");
        for _ in 0..20 {
            let _ = r.read_d().expect("race..karma");
        }
        let run = r.read_d().expect("run");
        let walk = r.read_d().expect("walk");
        let swim_run = r.read_d().expect("swim_run");
        let swim_walk = r.read_d().expect("swim_walk");
        for _ in 0..4 {
            let _ = r.read_d().expect("fl/fly speeds");
        }
        let move_mult = r.read_f().expect("move_mult");
        (run, walk, swim_run, swim_walk, move_mult)
    }

    fn decode_validate_location(pkt: &[u8]) -> (i32, i32, i32, i32, i32) {
        assert_eq!(pkt.first().copied(), Some(0x61), "expected ValidateLocation 0x61");
        let mut r = PacketReader::new(pkt);
        let oid = r.read_d().expect("oid");
        let x = r.read_d().expect("x");
        let y = r.read_d().expect("y");
        let z = r.read_d().expect("z");
        let head = r.read_d().expect("head");
        (oid, x, y, z, head)
    }

    #[derive(Debug, PartialEq)]
    struct Snapshot {
        run_speed: i32,
        walk_speed: i32,
        swim_speed: i32,
        atk_spd: i32,
        cast_spd: i32,
        p_atk: f64,
        m_atk: f64,
        p_def: f64,
        m_def: f64,
        crit_rate: f64,
        accur: f64,
        evasion: f64,
        max_hp: f32,
        max_mp: f32,
        max_cp: f32,
        hp_regen: f64,
        mp_regen: f64,
        cp_regen: f64,
    }

    fn capture_snapshot(state: &WorldState, conn_id: u64, char_id: i64) -> Snapshot {
        let view = state.sessions[&conn_id].actor.as_ref().expect("actor view");
        let snap = state.hot_world.get_entity(char_id as u32).expect("hot entity");
        Snapshot {
            run_speed: view.run_speed,
            walk_speed: view.walk_speed,
            swim_speed: view.swim_speed,
            atk_spd: view.atk_spd,
            cast_spd: view.cast_spd,
            p_atk: view.combat.p_atk,
            m_atk: view.combat.m_atk,
            p_def: view.combat.p_def,
            m_def: view.combat.m_def,
            crit_rate: view.combat.crit_rate,
            accur: view.combat.accur,
            evasion: view.combat.evasion,
            max_hp: snap.max_hp,
            max_mp: snap.max_mp,
            max_cp: snap.max_cp,
            hp_regen: view.hp_regen_per_s,
            mp_regen: view.mp_regen_per_s,
            cp_regen: view.cp_regen_per_s,
        }
    }

    fn spawn_baseline(
        runtime: &GameRuntime,
        state: &mut WorldState,
        conn_id: u64,
        account: &str,
        name: &str,
    ) -> i64 {
        let pid = spawn_player(runtime, state, conn_id, account, name, 0, 1, 83400, 147943, -3404);
        let now_ms = state.wall_clock.now_ms();
        let mut init_out = Vec::new();
        super::super::effects::refresh_player_after_effect_change(
            &runtime.world_data,
            &runtime.store,
            state,
            conn_id,
            now_ms,
            true,
            &mut init_out,
        );
        pid
    }

    #[test]
    fn toggle_on_emits_single_icon_boosts_all_stats_and_off_restores_exact_baseline() {
        let (_dir, runtime) = setup_runtime();
        let mut state = runtime.state.lock().unwrap();
        let p1 = spawn_baseline(&runtime, &mut state, 1, "adm1", "AdmBuffOne");
        let p2 = spawn_baseline(&runtime, &mut state, 2, "viewer1", "ViewerOne");
        state.sessions.get_mut(&1).unwrap().known_actors.insert(p2);
        let baseline = capture_snapshot(&state, 1, p1);
        let _ = state.hot_world.set_vitals(
            p1 as u32,
            10.0,
            baseline.max_hp,
            5.0,
            baseline.max_mp,
            0.0,
            baseline.max_cp,
        );

        // Open admin panel -> HTML initially shows OFF + FF6666.
        let mut out = Vec::new();
        open_admin_panel(&runtime.world_data, &mut state, 1, &mut out);
        let html_off = decode_npc_html(
            packets_for(&out, 1).iter().find(|p| p[0] == 0x0f).expect("panel html"),
        );
        assert!(html_off.contains("bypass -h admin-toggle-buff"));
        assert!(html_off.contains("Admin Buff: OFF (Toggle ON/OFF)"));
        assert!(html_off.contains("color=\"FF6666\">OFF</font>"));

        // Toggle ON via bypass.
        out.clear();
        runtime.on_html_link(&mut state, 1, "admin-toggle-buff", &mut out);
        assert!(state.sessions[&1].admin_buff_active);
        let p1_pkts = packets_for(&out, 1);
        let p2_pkts = packets_for(&out, 2);
        let abn_on = decode_abnormal_entries(
            p1_pkts.iter().find(|p| p[0] == 0x7f).expect("AbnormalStatusUpdate ON"),
        );
        assert_eq!(abn_on, vec![(ADMIN_BUFF_SKILL_ID as i32, ADMIN_BUFF_SKILL_LEVEL as i16, i32::MAX)]);
        assert!(p1_pkts.iter().any(|p| p[0] == 0x04), "UserInfo 0x04 ON");
        assert!(p1_pkts.iter().any(|p| p[0] == 0x0e), "StatusUpdate 0x0e ON");
        assert!(
            p2_pkts.iter().any(|p| p[0] == 0x03),
            "CharInfo 0x03 broadcast to AOI viewer ON"
        );
        let html_on = decode_npc_html(
            p1_pkts.iter().find(|p| p[0] == 0x0f).expect("refreshed panel html ON"),
        );
        assert!(html_on.contains("Admin Buff: ON (Toggle ON/OFF)"));
        assert!(html_on.contains("color=\"00FF00\">ON</font>"));

        // `bypass -h html Admin/main` (e.g. Back button) also renders live ON state.
        out.clear();
        runtime.on_html_link(&mut state, 1, "html Admin/main", &mut out);
        let html_main_on = decode_npc_html(
            packets_for(&out, 1).iter().find(|p| p[0] == 0x0f).expect("Admin/main html ON"),
        );
        assert!(html_main_on.contains("Admin Buff: ON (Toggle ON/OFF)"));
        assert!(html_main_on.contains("color=\"00FF00\">ON</font>"));

        // Verify boosted stats + full vitals restore + exact UserInfo/CharInfo swim wire match.
        let on_snap = capture_snapshot(&state, 1, p1);
        let hot_on = state.hot_world.get_entity(p1 as u32).unwrap();
        assert_eq!(on_snap.run_speed, ADMIN_BUFF_RUN_SPEED);
        assert_eq!(on_snap.walk_speed, ADMIN_BUFF_WALK_SPEED);
        assert_eq!(on_snap.swim_speed, ADMIN_BUFF_SWIM_SPEED);
        assert_eq!(on_snap.atk_spd, MAX_PATK_SPD);
        assert_eq!(on_snap.cast_spd, MAX_CAST_SPD);
        assert_eq!(on_snap.p_atk, ADMIN_BUFF_P_ATK);
        assert_eq!(on_snap.m_atk, ADMIN_BUFF_M_ATK);
        assert_eq!(on_snap.p_def, ADMIN_BUFF_P_DEF);
        assert_eq!(on_snap.m_def, ADMIN_BUFF_M_DEF);
        assert_eq!(on_snap.crit_rate, ADMIN_BUFF_CRIT_RATE);
        assert_eq!(on_snap.accur, ADMIN_BUFF_ACCURACY);
        assert_eq!(on_snap.evasion, ADMIN_BUFF_EVASION);
        assert_eq!(hot_on.hp, ADMIN_BUFF_MAX_HP as f32);
        assert_eq!(hot_on.max_hp, ADMIN_BUFF_MAX_HP as f32);
        assert_eq!(hot_on.mp, ADMIN_BUFF_MAX_MP as f32);
        assert_eq!(hot_on.max_mp, ADMIN_BUFF_MAX_MP as f32);
        assert_eq!(hot_on.cp, ADMIN_BUFF_MAX_CP as f32);
        assert_eq!(hot_on.max_cp, ADMIN_BUFF_MAX_CP as f32);
        assert_eq!(on_snap.hp_regen, ADMIN_BUFF_HP_REGEN_PER_S);
        assert_eq!(on_snap.mp_regen, ADMIN_BUFF_MP_REGEN_PER_S);
        assert_eq!(on_snap.cp_regen, ADMIN_BUFF_CP_REGEN_PER_S);

        // Check UserInfo (0x04) and CharInfo (0x03) emit exact run/swim speed == 500 via move_mult.
        let ui_pkt = p1_pkts.iter().find(|p| p[0] == 0x04).expect("UserInfo ON");
        let (ui_run, ui_walk, ui_swim_run, ui_swim_walk, ui_mult) =
            decode_user_info_movement(ui_pkt);
        let p1_view = state.sessions[&1].actor.as_ref().unwrap();
        assert_eq!((ui_run, ui_walk), (p1_view.base_run_speed, p1_view.base_walk_speed));
        assert_eq!(ui_swim_run, ui_run);
        assert_eq!(ui_swim_walk, ui_run);
        assert!((f64::from(ui_run) * ui_mult - f64::from(ADMIN_BUFF_RUN_SPEED)).abs() < 1e-6);
        assert!((f64::from(ui_swim_run) * ui_mult - f64::from(ADMIN_BUFF_SWIM_SPEED)).abs() < 1e-6);

        let ci_pkt = p2_pkts.iter().find(|p| p[0] == 0x03).expect("CharInfo ON");
        let (ci_run, ci_walk, ci_swim_run, ci_swim_walk, ci_mult) =
            decode_char_info_movement(ci_pkt);
        assert_eq!((ci_run, ci_walk, ci_swim_run, ci_swim_walk), (ui_run, ui_walk, ui_swim_run, ui_swim_walk));
        assert!((ci_mult - ui_mult).abs() < 1e-12);

        // Toggle OFF via bypass -> 0 icons, exact baseline restored, vitals clamped to restored max.
        out.clear();
        runtime.on_html_link(&mut state, 1, "admin-toggle-buff", &mut out);
        assert!(!state.sessions[&1].admin_buff_active);
        let p1_off = packets_for(&out, 1);
        let abn_off = decode_abnormal_entries(
            p1_off.iter().find(|p| p[0] == 0x7f).expect("AbnormalStatusUpdate OFF"),
        );
        assert!(abn_off.is_empty(), "OFF must emit 0 AbnormalStatusUpdate icons");
        assert!(p1_off.iter().any(|p| p[0] == 0x04), "UserInfo 0x04 OFF");
        assert!(p1_off.iter().any(|p| p[0] == 0x0e), "StatusUpdate 0x0e OFF");
        assert!(
            packets_for(&out, 2).iter().any(|p| p[0] == 0x03),
            "CharInfo 0x03 broadcast to AOI viewer OFF"
        );
        let html_off_again = decode_npc_html(
            p1_off.iter().find(|p| p[0] == 0x0f).expect("refreshed panel html OFF"),
        );
        assert!(html_off_again.contains("Admin Buff: OFF (Toggle ON/OFF)"));
        assert!(html_off_again.contains("color=\"FF6666\">OFF</font>"));

        let restored = capture_snapshot(&state, 1, p1);
        assert_eq!(restored, baseline, "OFF must restore exact baseline stats");
        let hot_off = state.hot_world.get_entity(p1 as u32).unwrap();
        assert!(hot_off.hp <= hot_off.max_hp && hot_off.max_hp == baseline.max_hp);
        assert!(hot_off.mp <= hot_off.max_mp && hot_off.max_mp == baseline.max_mp);
        assert!(hot_off.cp <= hot_off.max_cp && hot_off.max_cp == baseline.max_cp);
    }

    #[test]
    fn non_gm_denied_on_bypass_and_dot_command_and_extra_args() {
        let (_dir, runtime) = setup_runtime();
        let mut state = runtime.state.lock().unwrap();
        let _p1 = spawn_baseline(&runtime, &mut state, 1, "norm1", "RegularJoe");
        {
            let s = state.sessions.get_mut(&1).unwrap();
            s.active_admin_panel = false;
            s.gm_duty = false;
        }

        // Bypass denied.
        let mut out = Vec::new();
        runtime.on_html_link(&mut state, 1, "admin-toggle-buff", &mut out);
        assert_eq!(packets_for(&out, 1).iter().map(|p| p[0]).collect::<Vec<_>>(), vec![0x25]);
        assert!(!state.sessions[&1].admin_buff_active);

        // Dot-command denied (and not broadcast as public chat).
        out.clear();
        runtime.on_speak(&mut state, 1, CHAT_ALL, ".adminbuff".to_string(), None, &mut out);
        assert_eq!(packets_for(&out, 1).iter().map(|p| p[0]).collect::<Vec<_>>(), vec![0x25]);
        assert!(!state.sessions[&1].admin_buff_active);

        // Even with gm_duty enabled, extra args are denied on both bypass and dot-command.
        state.sessions.get_mut(&1).unwrap().gm_duty = true;
        out.clear();
        runtime.on_html_link(&mut state, 1, "admin-toggle-buff on", &mut out);
        assert_eq!(packets_for(&out, 1).iter().map(|p| p[0]).collect::<Vec<_>>(), vec![0x25]);
        assert!(!state.sessions[&1].admin_buff_active);

        out.clear();
        runtime.on_speak(&mut state, 1, CHAT_ALL, ".adminbuff extra".to_string(), None, &mut out);
        assert_eq!(packets_for(&out, 1).iter().map(|p| p[0]).collect::<Vec<_>>(), vec![0x25]);
        assert!(!state.sessions[&1].admin_buff_active);

        // gm_duty authorizes `.adminbuff` ON, then revoking gm_duty blocks toggle OFF replay.
        out.clear();
        runtime.on_speak(&mut state, 1, CHAT_ALL, ".adminbuff".to_string(), None, &mut out);
        assert!(state.sessions[&1].admin_buff_active);
        let abn = decode_abnormal_entries(
            packets_for(&out, 1).iter().find(|p| p[0] == 0x7f).expect("0x7f on .adminbuff"),
        );
        assert_eq!(abn.len(), 1);

        state.sessions.get_mut(&1).unwrap().gm_duty = false;
        out.clear();
        runtime.on_html_link(&mut state, 1, "admin-toggle-buff", &mut out);
        assert_eq!(packets_for(&out, 1).iter().map(|p| p[0]).collect::<Vec<_>>(), vec![0x25]);
        assert!(state.sessions[&1].admin_buff_active, "denied replay must not mutate state");
    }

    #[test]
    fn immune_to_slot_eviction_packet_cap_and_cancel_dispel() {
        let (_dir, runtime) = setup_runtime();
        let mut state = runtime.state.lock().unwrap();
        let p1 = spawn_baseline(&runtime, &mut state, 1, "evict1", "EvictHero");
        let now_ms = state.wall_clock.now_ms();
        state.sessions.get_mut(&1).unwrap().gm_duty = true;

        let mut out = Vec::new();
        runtime.on_speak(&mut state, 1, CHAT_ALL, ".adminbuff".to_string(), None, &mut out);
        assert!(state.sessions[&1].admin_buff_active);
        assert!(state.sessions[&1].effects.is_empty(), "must not consume a player buff slot");

        // Fill 35 active buff slots (exceeding canonical 20 buff slots AND 30 packet cap).
        let mut next_seq = state.npc_world.next_effect_seq;
        for i in 0..35u32 {
            let eff = ActiveEffect {
                key: format!("filler_buff_{i}"),
                id: 5000 + i,
                level: 1,
                name: format!("Filler {i}"),
                kind: EffectKind::Buff,
                category: "filler".to_string(),
                stack_family: Some(format!("fam_{i}")),
                stack_order: 1.0,
                dispellable: true,
                toggle: false,
                stats: vec![("pDefAdd".to_string(), 1.0)],
                conditional_stats: Vec::new(),
                bool_stats: Vec::new(),
                dot: None,
                hot: None,
                mana_dot: None,
                mana_hot: None,
                source_id: 0,
                source_playable: false,
                expires_at_ms: Some(now_ms + 600_000),
                sequence: 0,
            };
            let _ = apply_to_store_with_limits(
                &mut state.sessions.get_mut(&1).unwrap().effects,
                &mut next_seq,
                eff,
                now_ms,
                l2_hot_combat_core::EffectSlotLimits::clamped(20, 10),
            );
        }
        // Also apply a real Haste buff (1086) which shares stackFamily "pAtkSpeedUp" with 7029.
        if let Some(haste) = build_admin_buff_effect(&runtime.world_data, 1086, 2, now_ms) {
            let _ = apply_to_store_with_limits(
                &mut state.sessions.get_mut(&1).unwrap().effects,
                &mut next_seq,
                haste,
                now_ms,
                l2_hot_combat_core::EffectSlotLimits::clamped(20, 10),
            );
        }
        state.npc_world.next_effect_seq = next_seq;
        let triples = collect_packet_effect_triples_with_admin_buff(
            &state.sessions[&1].effects,
            now_ms,
            false,
            SELF_PACKET_LIMIT,
            state.sessions[&1].admin_buff_active,
        );
        assert!(triples.len() / 3 <= SELF_PACKET_LIMIT);
        assert_eq!(&triples[0..3], &[ADMIN_BUFF_SKILL_ID as i32, ADMIN_BUFF_SKILL_LEVEL, i32::MAX]);

        let abn_pkt = build_abnormal_status_update_packet_with_admin_buff(
            &state.sessions[&1].effects,
            now_ms,
            state.sessions[&1].admin_buff_active,
        );
        let entries = decode_abnormal_entries(&abn_pkt);
        assert_eq!(entries[0], (ADMIN_BUFF_SKILL_ID as i32, ADMIN_BUFF_SKILL_LEVEL as i16, i32::MAX));
        assert!(entries.len() <= SELF_PACKET_LIMIT);

        // Simulate Cancel wiping every dispellable buff in `session.effects`.
        state.sessions.get_mut(&1).unwrap().effects.retain(|e| !e.dispellable);
        assert!(state.sessions[&1].admin_buff_active, "Cancel must never strip Admin Buff");
        let after_cancel = decode_abnormal_entries(&build_abnormal_status_update_packet_with_admin_buff(
            &state.sessions[&1].effects,
            now_ms,
            state.sessions[&1].admin_buff_active,
        ));
        assert_eq!(
            after_cancel[0],
            (ADMIN_BUFF_SKILL_ID as i32, ADMIN_BUFF_SKILL_LEVEL as i16, i32::MAX)
        );

        // Incoming extreme damage is mitigated cleanly and never yields NaN/Inf/negative.
        assert_eq!(mitigate_incoming_damage(f32::NAN), 0.0);
        assert_eq!(mitigate_incoming_damage(f32::INFINITY), 0.0);
        assert_eq!(mitigate_incoming_damage(-100.0), 0.0);
        assert_eq!(mitigate_incoming_damage(1.0), 1.0);
        assert_eq!(mitigate_incoming_damage(10_000.0), 100.0);
        assert_eq!(mitigate_incoming_damage(1e12), ADMIN_BUFF_MAX_INCOMING_HIT as f32);

        // Playable attacker (absent from npc_world.npcs): 100 mitigated damage absorbs into CP.
        let before_cp = state.hot_world.get_entity(p1 as u32).unwrap().cp;
        out.clear();
        let hp_lost_cp = apply_damage_to_player(
            Some((&runtime.world_data, &runtime.store)),
            &mut state,
            999_999,
            p1 as u32,
            10_000,
            now_ms,
            false,
            false,
            None,
            &mut out,
        );
        assert_eq!(hp_lost_cp, 0);
        let after_cp = state.hot_world.get_entity(p1 as u32).unwrap().cp;
        assert_eq!(before_cp - after_cp, 100.0);

        // With CP depleted, 10_000 raw damage deals exactly 100 HP damage (99% reduction).
        let _ = state.hot_world.set_vitals(
            p1 as u32,
            ADMIN_BUFF_MAX_HP as f32,
            ADMIN_BUFF_MAX_HP as f32,
            ADMIN_BUFF_MAX_MP as f32,
            ADMIN_BUFF_MAX_MP as f32,
            0.0,
            ADMIN_BUFF_MAX_CP as f32,
        );
        let before_hp = state.hot_world.get_entity(p1 as u32).unwrap().hp;
        out.clear();
        let lost = apply_damage_to_player(
            Some((&runtime.world_data, &runtime.store)),
            &mut state,
            999_999,
            p1 as u32,
            10_000,
            now_ms,
            false,
            false,
            None,
            &mut out,
        );
        assert_eq!(lost, 100);
        let after_hp = state.hot_world.get_entity(p1 as u32).unwrap().hp;
        assert_eq!(before_hp - after_hp, 100.0);
    }

    #[test]
    fn extreme_baselines_never_overflow_or_produce_nan() {
        let (_dir, runtime) = setup_runtime();
        let mut state = runtime.state.lock().unwrap();
        let _p1 = spawn_baseline(&runtime, &mut state, 1, "ext1", "ExtremeHero");
        let mut combat = state.sessions[&1].actor.as_ref().unwrap().combat;
        combat.p_atk = f64::INFINITY;
        combat.m_atk = f64::NAN;
        combat.p_def = -50.0;
        combat.m_def = 1e30;
        combat.accur = f64::NAN;
        combat.evasion = f64::INFINITY;
        combat.crit_rate = 1e9;
        combat.crit_damage_mul = f64::NAN;
        combat.m_crit_rate_mul = f64::INFINITY;
        combat.m_crit_rate_add = f64::NAN;
        apply_admin_buff_combat_stats(&mut combat, f64::NAN);
        assert_eq!(combat.p_atk, ADMIN_BUFF_P_ATK);
        assert_eq!(combat.m_atk, ADMIN_BUFF_M_ATK);
        assert_eq!(combat.p_def, ADMIN_BUFF_P_DEF);
        assert_eq!(combat.m_def, ADMIN_BUFF_STAT_CAP);
        assert_eq!(combat.accur, ADMIN_BUFF_ACCURACY);
        assert_eq!(combat.evasion, ADMIN_BUFF_EVASION);
        assert_eq!(combat.crit_rate, MAX_CRIT_RATE as f64);
        assert_eq!(combat.crit_damage_mul, ADMIN_BUFF_CRIT_DAMAGE_MUL);
        assert_eq!(combat.m_crit_rate_mul, ADMIN_BUFF_M_CRIT_RATE_MUL);
        assert_eq!(combat.m_crit_rate_add, MAX_MAGIC_CRIT_PERMILLE as f64);
        assert!(combat.atk_spd_mult.is_finite() && combat.atk_spd_mult > 0.0);

        let (hp, mp, cp) = apply_admin_buff_vitals(f64::NAN, -1.0, 1e20);
        assert_eq!((hp, mp, cp), (ADMIN_BUFF_MAX_HP, ADMIN_BUFF_MAX_MP, ADMIN_BUFF_STAT_CAP));
        let (rhp, rmp, rcp) = apply_admin_buff_regen(f64::INFINITY, f64::NAN, 1e20);
        assert_eq!(
            (rhp, rmp, rcp),
            (ADMIN_BUFF_HP_REGEN_PER_S, ADMIN_BUFF_MP_REGEN_PER_S, ADMIN_BUFF_STAT_CAP)
        );
    }

    #[test]
    fn death_and_relog_clear_admin_buff_and_emit_clean_icon_reset() {
        let (_dir, runtime) = setup_runtime();
        let mut state = runtime.state.lock().unwrap();
        let p1 = spawn_baseline(&runtime, &mut state, 1, "life1", "LifeHero");
        let baseline = capture_snapshot(&state, 1, p1);
        state.sessions.get_mut(&1).unwrap().gm_duty = true;

        // Turn ON, then force lethal damage by turning hp down to 1 and hitting for 500 -> dies (1 <= 5).
        let mut out = Vec::new();
        runtime.on_speak(&mut state, 1, CHAT_ALL, ".adminbuff".to_string(), None, &mut out);
        assert!(state.sessions[&1].admin_buff_active);
        let _ = state.hot_world.set_vitals(
            p1 as u32,
            1.0,
            ADMIN_BUFF_MAX_HP as f32,
            100.0,
            ADMIN_BUFF_MAX_MP as f32,
            0.0,
            ADMIN_BUFF_MAX_CP as f32,
        );
        let now_ms = state.wall_clock.now_ms();
        out.clear();
        let _ = apply_damage_to_player(
            Some((&runtime.world_data, &runtime.store)),
            &mut state,
            999_999,
            p1 as u32,
            500,
            now_ms,
            false,
            false,
            None,
            &mut out,
        );
        assert!(!state.sessions[&1].admin_buff_active, "death must clear Admin Buff");
        let abn_death = decode_abnormal_entries(
            packets_for(&out, 1)
                .iter()
                .find(|p| p[0] == 0x7f)
                .expect("death must emit AbnormalStatusUpdate clearing icon"),
        );
        assert!(abn_death.is_empty());

        // Relog after toggling ON clears Admin Buff and restores baseline stats & 0 icons.
        let _ = state
            .hot_world
            .set_flags(p1 as u32, super::super::FLAG_ALIVE | super::super::FLAG_REAL_PLAYER);
        let _ = state.hot_world.set_vitals(
            p1 as u32,
            100.0,
            baseline.max_hp,
            50.0,
            baseline.max_mp,
            0.0,
            baseline.max_cp,
        );
        state.sessions.get_mut(&1).unwrap().gm_duty = true;
        out.clear();
        runtime.on_speak(&mut state, 1, CHAT_ALL, ".adminbuff".to_string(), None, &mut out);
        assert!(state.sessions[&1].admin_buff_active);

        out.clear();
        despawn_session_actor(&mut state, &runtime.store, 1, &mut out);
        assert!(!state.sessions[&1].admin_buff_active, "logout must clear Admin Buff");
        state.sessions.get_mut(&1).unwrap().phase = ConnPhase::Lobby;
        state.sessions.get_mut(&1).unwrap().selected_char_id = Some(p1);
        out.clear();
        runtime.on_enter_world(&mut state, 1, &mut out);
        runtime.on_appeared(&mut state, 1, &mut out);
        assert!(!state.sessions[&1].admin_buff_active, "relog must start with Admin Buff OFF");
        assert_eq!(capture_snapshot(&state, 1, p1), baseline);
    }

    #[test]
    fn speed_500_moves_and_validates_without_clamping_while_non_admin_stays_c4_capped() {
        let (_dir, runtime) = setup_runtime();
        let mut state = runtime.state.lock().unwrap();
        let p1 = spawn_baseline(&runtime, &mut state, 1, "spd1", "SpeedAdmin");
        let p2 = spawn_baseline(&runtime, &mut state, 2, "spd2", "SpeedNormal");
        state.sessions.get_mut(&1).unwrap().known_actors.insert(p2);
        state.sessions.get_mut(&2).unwrap().known_actors.insert(p1);
        state.sessions.get_mut(&1).unwrap().gm_duty = true;

        let now_ms = state.wall_clock.now_ms();
        let make_speed_buff = |seq: u64| ActiveEffect {
            key: "test_mega_speed".to_string(),
            id: 9901,
            level: 1,
            name: "Mega Speed".to_string(),
            kind: EffectKind::Buff,
            category: "buff".to_string(),
            stack_family: Some("test_mega_speed".to_string()),
            stack_order: 1.0,
            dispellable: true,
            toggle: false,
            stats: vec![("runSpdAdd".to_string(), 300.0)],
            conditional_stats: Vec::new(),
            bool_stats: Vec::new(),
            dot: None,
            hot: None,
            mana_dot: None,
            mana_hot: None,
            source_id: 0,
            source_playable: false,
            expires_at_ms: Some(now_ms + 600_000),
            sequence: seq,
        };
        state.sessions.get_mut(&1).unwrap().effects.push(make_speed_buff(1));
        state.sessions.get_mut(&2).unwrap().effects.push(make_speed_buff(2));

        // Non-admin stays strictly capped at canonical C4 MAX_RUN_SPD (250) in UserInfo and CharInfo.
        let mut out = Vec::new();
        super::super::effects::refresh_player_after_effect_change(
            &runtime.world_data,
            &runtime.store,
            &mut state,
            2,
            now_ms,
            true,
            &mut out,
        );
        let p2_view = state.sessions[&2].actor.as_ref().unwrap();
        assert_eq!(p2_view.run_speed, MAX_RUN_SPD);
        assert!(p2_view.walk_speed <= MAX_RUN_SPD);
        let p2_ui = packets_for(&out, 2).into_iter().find(|p| p[0] == 0x04).expect("p2 UserInfo");
        let p2_ci = packets_for(&out, 1).into_iter().find(|p| p[0] == 0x03).expect("p2 CharInfo");
        let (p2_ui_run, p2_ui_walk, p2_ui_swim, p2_ui_swim_w, p2_ui_mult) =
            decode_user_info_movement(&p2_ui);
        let (p2_ci_run, p2_ci_walk, p2_ci_swim, p2_ci_swim_w, p2_ci_mult) =
            decode_char_info_movement(&p2_ci);
        let expected_capped_mult = f64::from(MAX_RUN_SPD) / f64::from(p2_ui_run);
        assert!((p2_ui_mult - expected_capped_mult).abs() < 1e-9);
        assert_eq!(p2_ui_swim, (50.0 / expected_capped_mult).round() as i32);
        assert_eq!(p2_ui_swim_w, p2_ui_swim);
        assert_eq!(
            (p2_ci_run, p2_ci_walk, p2_ci_swim, p2_ci_swim_w),
            (p2_ui_run, p2_ui_walk, p2_ui_swim, p2_ui_swim_w)
        );
        assert!((p2_ci_mult - p2_ui_mult).abs() < 1e-12);

        // Admin Buff player starts capped at 250 while OFF.
        out.clear();
        super::super::effects::refresh_player_after_effect_change(
            &runtime.world_data,
            &runtime.store,
            &mut state,
            1,
            now_ms,
            true,
            &mut out,
        );
        assert_eq!(state.sessions[&1].actor.as_ref().unwrap().run_speed, MAX_RUN_SPD);

        // Toggle ON -> run/walk/swim lifted to 500; CharInfo and UserInfo match.
        out.clear();
        runtime.on_speak(&mut state, 1, CHAT_ALL, ".adminbuff".to_string(), None, &mut out);
        assert!(state.sessions[&1].admin_buff_active);
        let p1_on = state.sessions[&1].actor.as_ref().unwrap();
        assert_eq!(p1_on.run_speed, ADMIN_BUFF_RUN_SPEED);
        assert_eq!(p1_on.walk_speed, ADMIN_BUFF_WALK_SPEED);
        assert_eq!(p1_on.swim_speed, ADMIN_BUFF_SWIM_SPEED);

        // Walking gait also scales move_mult and swim_wire to exact 500 effective speed.
        if let Some(s) = state.sessions.get_mut(&1) {
            s.walking = true;
        }
        out.clear();
        super::super::effects::refresh_player_after_effect_change(
            &runtime.world_data,
            &runtime.store,
            &mut state,
            1,
            now_ms,
            true,
            &mut out,
        );
        let w_ui = packets_for(&out, 1).into_iter().find(|p| p[0] == 0x04).expect("walk UserInfo");
        let w_ci = packets_for(&out, 2).into_iter().find(|p| p[0] == 0x03).expect("walk CharInfo");
        let (_w_run, w_walk, w_swim, w_swim_w, w_mult) = decode_user_info_movement(&w_ui);
        let (_cw_run, _cw_walk, cw_swim, cw_swim_w, cw_mult) = decode_char_info_movement(&w_ci);
        assert_eq!(w_swim, w_walk);
        assert_eq!(w_swim_w, w_walk);
        assert!((f64::from(w_walk) * w_mult - f64::from(ADMIN_BUFF_WALK_SPEED)).abs() < 1e-6);
        assert!((f64::from(w_swim) * w_mult - f64::from(ADMIN_BUFF_SWIM_SPEED)).abs() < 1e-6);
        assert_eq!((cw_swim, cw_swim_w), (w_swim, w_swim_w));
        assert!((cw_mult - w_mult).abs() < 1e-12);

        // Back to running gait: verify MoveToLocation, step_movement, and ValidatePosition at 500 u/s.
        if let Some(s) = state.sessions.get_mut(&1) {
            s.pending_appear = None;
            s.teleport_pending_until_ms = 0;
            s.falling_until_ms = 0;
            s.in_water = false;
            s.walking = false;
            if let Some(a) = s.actor.as_mut() {
                a.walking = false;
            }
        }
        let _ = state.hot_world.set_position(p1 as u32, 83400.0, 147943.0, -3404.0);
        out.clear();
        runtime.on_move_to_location(&mut state, 1, 84400, 147943, -3404, &mut out);
        let moving = state.hot_world.get_entity(p1 as u32).unwrap();
        assert_eq!(moving.move_speed, ADMIN_BUFF_RUN_SPEED as f32);
        let _ = state.hot_world.step_movement(1.0, false);
        let stepped = state.hot_world.get_entity(p1 as u32).unwrap();
        assert!((stepped.x - 83900.0).abs() < 1e-2, "expected 500u step, got x={}", stepped.x);

        // ValidatePosition accepts the 500u-moved position and +400u lag offset within 512u tolerance.
        out.clear();
        runtime.on_validate_position(&mut state, 1, 83900, 147943, -3404, 0, 0, &mut out);
        let vp_pkt = packets_for(&out, 1).into_iter().find(|p| p[0] == 0x61).expect("ValidateLocation");
        let (_oid, vx, vy, vz, _head) = decode_validate_location(&vp_pkt);
        assert_eq!((vx, vy, vz), (83900, 147943, -3404));

        out.clear();
        runtime.on_validate_position(&mut state, 1, 84300, 147943, -3404, 0, 0, &mut out);
        let vp_lag = packets_for(&out, 1).into_iter().find(|p| p[0] == 0x61).expect("ValidateLocation lag");
        let (_oid, lx, ly, lz, _head) = decode_validate_location(&vp_lag);
        assert_eq!((lx, ly, lz), (84300, 147943, -3404));

        // Swim movement also runs at 500 u/s when in water.
        state.sessions.get_mut(&1).unwrap().in_water = true;
        out.clear();
        runtime.on_move_to_location(&mut state, 1, 84900, 147943, -3404, &mut out);
        assert_eq!(state.hot_world.get_entity(p1 as u32).unwrap().move_speed, ADMIN_BUFF_SWIM_SPEED as f32);
        let _ = state.hot_world.step_movement(0.5, false);
        let swum = state.hot_world.get_entity(p1 as u32).unwrap();
        assert!((swum.x - 84550.0).abs() < 1e-2, "expected 250u swim half-second step, got x={}", swum.x);

        // Toggle OFF restores canonical C4 250 cap even with the +300 runSpdAdd buff still active.
        out.clear();
        runtime.on_speak(&mut state, 1, CHAT_ALL, ".adminbuff".to_string(), None, &mut out);
        assert!(!state.sessions[&1].admin_buff_active);
        let p1_off = state.sessions[&1].actor.as_ref().unwrap();
        assert_eq!(p1_off.run_speed, MAX_RUN_SPD);
        assert!(p1_off.walk_speed <= MAX_RUN_SPD);
        assert_eq!(p1_off.swim_speed, 50);
        let off_ui = packets_for(&out, 1).into_iter().find(|p| p[0] == 0x04).expect("off UserInfo");
        let (off_run, _off_walk, off_swim, _off_swim_w, off_mult) = decode_user_info_movement(&off_ui);
        let off_expected_mult = f64::from(MAX_RUN_SPD) / f64::from(off_run);
        assert!((off_mult - off_expected_mult).abs() < 1e-9);
        assert_eq!(off_swim, (50.0 / off_expected_mult).round() as i32);
    }

    #[test]
    fn render_admin_main_html_keeps_both_buttons_independent_and_within_limit() {
        let raw = include_str!("../../../../data/Html/Admin/main.html");
        for (self_on, bots_on) in [(false, false), (true, false), (false, true), (true, true)] {
            let rendered = render_admin_main_html(raw, self_on, bots_on);
            assert!(
                !rendered.contains("%ADMIN_"),
                "unreplaced token left in rendered Admin/main.html: self={self_on} bots={bots_on}"
            );
            let utf16_bytes = rendered.encode_utf16().count() * 2;
            assert!(
                utf16_bytes <= 8192,
                "rendered Admin/main.html exceeded 8192 UTF-16LE bytes: {utf16_bytes}"
            );
            let (sc, st) = if self_on { ("00FF00", "ON") } else { ("FF6666", "OFF") };
            let (bc, bt) = if bots_on { ("00FF00", "ON") } else { ("FF6666", "OFF") };
            assert!(rendered.contains(&format!("Admin Buff (single icon, super stats): <font color=\"{sc}\">{st}</font>")));
            assert!(rendered.contains(&format!("<a action=\"bypass -h admin-toggle-buff\">Admin Buff: {st} (Toggle ON/OFF)</a>")));
            assert!(rendered.contains(&format!("Bot Admin Buff (player-bots only): <font color=\"{bc}\">{bt}</font>")));
            assert!(rendered.contains(&format!("<a action=\"bypass -h admin-toggle-bot-buff\">Bot Admin Buff: {bt} (Toggle ON/OFF)</a>")));
        }
    }

    #[test]
    fn pos_in_bot_buff_region_handles_boundaries_negatives_and_non_finite() {
        // Unfiltered matches all finite and non-finite coords.
        assert!(pos_in_bot_buff_region(None, -84200.0, 243000.0));
        assert!(pos_in_bot_buff_region(None, 0.0, 0.0));

        // Region 17_25 spans x in [-98304, -65536), y in [229376, 262144).
        let ti = Some((17, 25));
        assert!(pos_in_bot_buff_region(ti, -98304.0, 229376.0));
        assert!(pos_in_bot_buff_region(ti, -84200.0, 243000.0));
        assert!(pos_in_bot_buff_region(ti, -65536.1, 262143.9));
        assert!(!pos_in_bot_buff_region(ti, -98304.1, 229376.0));
        assert!(!pos_in_bot_buff_region(ti, -65536.0, 243000.0));
        assert!(!pos_in_bot_buff_region(ti, -84200.0, 229375.9));
        assert!(!pos_in_bot_buff_region(ti, -84200.0, 262144.0));

        // Non-finite and out-of-range coordinates never wrap into a valid region.
        assert!(!pos_in_bot_buff_region(ti, f64::NAN, 243000.0));
        assert!(!pos_in_bot_buff_region(ti, -84200.0, f64::INFINITY));
        assert!(!pos_in_bot_buff_region(ti, f64::NEG_INFINITY, 243000.0));
        assert!(!pos_in_bot_buff_region(ti, 1e20, 243000.0));
        assert!(!pos_in_bot_buff_region(ti, -1e20, 243000.0));
    }

    fn decode_speak_text(pkt: &[u8]) -> String {
        assert_eq!(pkt.first().copied(), Some(0x4a), "expected CreatureSay 0x4a");
        let mut r = PacketReader::new(pkt);
        let _oid = r.read_d().expect("oid");
        let _chat_type = r.read_d().expect("chat type");
        let _speaker = r.read_s().expect("speaker");
        r.read_s().expect("text")
    }

    #[test]
    fn bot_admin_buff_auth_args_independence_and_feature_behavior() {
        let (_dir, runtime) = setup_runtime();
        let mut state = runtime.state.lock().unwrap();
        let gm = spawn_baseline(&runtime, &mut state, 1, "botgm", "BotGmAdmin");
        let _viewer = spawn_baseline(&runtime, &mut state, 2, "botview", "RegularViewer");
        state.sim.config.bot_population.admin_buff_bots_region = Some((17, 25));

        // Non-GM caller denied on bypass and dot-commands (and never broadcast as chat).
        {
            let s = state.sessions.get_mut(&1).unwrap();
            s.active_admin_panel = false;
            s.gm_duty = false;
        }
        let mut out = Vec::new();
        runtime.on_html_link(&mut state, 1, "admin-toggle-bot-buff", &mut out);
        assert_eq!(packets_for(&out, 1).iter().map(|p| p[0]).collect::<Vec<_>>(), vec![0x25]);
        assert!(!state.sim.admin_buff_bots);
        assert!(packets_for(&out, 2).is_empty());

        for cmd in [".botadminbuff", ".botadminbuff on", ".botadminbuff off"] {
            out.clear();
            runtime.on_speak(&mut state, 1, CHAT_ALL, cmd.to_string(), None, &mut out);
            assert_eq!(packets_for(&out, 1).iter().map(|p| p[0]).collect::<Vec<_>>(), vec![0x25]);
            assert!(!state.sim.admin_buff_bots);
            assert!(packets_for(&out, 2).is_empty());
        }

        // Open panel and verify malformed/extra args are rejected even for GM.
        out.clear();
        open_admin_panel(&runtime.world_data, &mut state, 1, &mut out);
        let init_html = decode_npc_html(
            packets_for(&out, 1).iter().find(|p| p[0] == 0x0f).expect("initial Admin/main"),
        );
        assert!(!init_html.contains("%ADMIN_"));
        assert!(init_html.contains("Bot Admin Buff: OFF (Toggle ON/OFF)"));

        out.clear();
        runtime.on_html_link(&mut state, 1, "admin-toggle-bot-buff on", &mut out);
        assert_eq!(packets_for(&out, 1).iter().map(|p| p[0]).collect::<Vec<_>>(), vec![0x25]);
        for bad in [
            ".botadminbuff foo",
            ".botadminbuff on extra",
            ".botadminbuff off extra",
            ".botadminbuff  on",
            ".botadminbuff ON",
        ] {
            out.clear();
            runtime.on_speak(&mut state, 1, CHAT_ALL, bad.to_string(), None, &mut out);
            assert_eq!(packets_for(&out, 1).iter().map(|p| p[0]).collect::<Vec<_>>(), vec![0x25]);
        }

        // GM does not need to be alive to toggle Bot Admin Buff.
        let _ = state.hot_world.set_flags(gm as u32, super::super::FLAG_REAL_PLAYER);

        #[cfg(feature = "bots")]
        {
            // Toggle Button 2 ON via bypass -> Button 1 stays OFF; viewer player unaffected.
            out.clear();
            runtime.on_html_link(&mut state, 1, "admin-toggle-bot-buff", &mut out);
            assert!(state.sim.admin_buff_bots);
            assert!(!state.sessions[&1].admin_buff_active);
            assert!(!state.sessions[&2].admin_buff_active);
            let html_after = decode_npc_html(
                packets_for(&out, 1).iter().find(|p| p[0] == 0x0f).expect("refreshed Admin/main"),
            );
            assert!(html_after.contains("Admin Buff: OFF (Toggle ON/OFF)"));
            assert!(html_after.contains("Bot Admin Buff: ON (Toggle ON/OFF)"));
            assert!(html_after.contains("color=\"00FF00\">ON</font>"));

            // `bypass -h html Admin/main` preserves both live states.
            out.clear();
            runtime.on_html_link(&mut state, 1, "html Admin/main", &mut out);
            let html_main = decode_npc_html(
                packets_for(&out, 1).iter().find(|p| p[0] == 0x0f).expect("Admin/main"),
            );
            assert!(html_main.contains("Admin Buff: OFF (Toggle ON/OFF)"));
            assert!(html_main.contains("Bot Admin Buff: ON (Toggle ON/OFF)"));

            // Toggle Button 1 ON while alive -> Button 2 stays ON in refreshed HTML.
            let _ = state
                .hot_world
                .set_flags(gm as u32, super::super::FLAG_ALIVE | super::super::FLAG_REAL_PLAYER);
            out.clear();
            runtime.on_html_link(&mut state, 1, "admin-toggle-buff", &mut out);
            assert!(state.sessions[&1].admin_buff_active);
            assert!(state.sim.admin_buff_bots);
            let html_both_on = decode_npc_html(
                packets_for(&out, 1).iter().find(|p| p[0] == 0x0f).expect("both ON Admin/main"),
            );
            assert!(html_both_on.contains("Admin Buff: ON (Toggle ON/OFF)"));
            assert!(html_both_on.contains("Bot Admin Buff: ON (Toggle ON/OFF)"));

            // `.botadminbuff off` (idempotent), `.botadminbuff on` (idempotent), bare toggle OFF.
            out.clear();
            runtime.on_speak(&mut state, 1, CHAT_ALL, ".botadminbuff off".to_string(), None, &mut out);
            assert!(!state.sim.admin_buff_bots);
            assert!(state.sessions[&1].admin_buff_active, "Button 1 must stay independent");
            let notice_off = decode_speak_text(
                packets_for(&out, 1).iter().find(|p| p[0] == 0x4a).expect("Speak OFF"),
            );
            assert!(
                notice_off.starts_with("Bot Admin Buff: OFF (region 17_25,"),
                "unexpected OFF notice: {notice_off:?}"
            );

            out.clear();
            runtime.on_speak(&mut state, 1, CHAT_ALL, ".botadminbuff off".to_string(), None, &mut out);
            assert!(!state.sim.admin_buff_bots);

            out.clear();
            runtime.on_speak(&mut state, 1, CHAT_ALL, ".botadminbuff on".to_string(), None, &mut out);
            assert!(state.sim.admin_buff_bots);
            let notice_on = decode_speak_text(
                packets_for(&out, 1).iter().find(|p| p[0] == 0x4a).expect("Speak ON"),
            );
            assert!(
                notice_on.starts_with("Bot Admin Buff: ON (region 17_25,"),
                "unexpected ON notice: {notice_on:?}"
            );

            out.clear();
            runtime.on_speak(&mut state, 1, CHAT_ALL, ".botadminbuff on".to_string(), None, &mut out);
            assert!(state.sim.admin_buff_bots);

            out.clear();
            runtime.on_speak(&mut state, 1, CHAT_ALL, ".botadminbuff".to_string(), None, &mut out);
            assert!(!state.sim.admin_buff_bots);
        }

        #[cfg(not(feature = "bots"))]
        {
            out.clear();
            runtime.on_html_link(&mut state, 1, "admin-toggle-bot-buff", &mut out);
            assert!(!state.sim.admin_buff_bots);
            let pkts = packets_for(&out, 1);
            assert!(pkts.iter().any(|p| p[0] == 0x25), "ActionFailed when bots disabled");
            let html_after = decode_npc_html(
                pkts.iter().find(|p| p[0] == 0x0f).expect("refreshed Admin/main"),
            );
            assert!(!html_after.contains("%ADMIN_"));
            assert!(html_after.contains("Bot Admin Buff: OFF (Toggle ON/OFF)"));
            assert!(html_after.contains("color=\"FF6666\">OFF</font>"));
            let notice_disabled = decode_speak_text(
                pkts.iter().find(|p| p[0] == 0x4a).expect("Speak disabled"),
            );
            assert_eq!(
                notice_disabled,
                "Bot Admin Buff unavailable (bots feature disabled)."
            );

            out.clear();
            runtime.on_speak(&mut state, 1, CHAT_ALL, ".botadminbuff on".to_string(), None, &mut out);
            assert!(!state.sim.admin_buff_bots);
            let cmd_pkts = packets_for(&out, 1);
            assert!(cmd_pkts.iter().any(|p| p[0] == 0x25));
            let notice_cmd_disabled = decode_speak_text(
                cmd_pkts.iter().find(|p| p[0] == 0x4a).expect("Speak disabled on dot cmd"),
            );
            assert_eq!(
                notice_cmd_disabled,
                "Bot Admin Buff unavailable (bots feature disabled)."
            );
        }
    }
}
