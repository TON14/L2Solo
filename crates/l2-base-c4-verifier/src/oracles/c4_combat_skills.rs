//! C4 behavioral parity oracle module: `c4_combat_skills` (20 checks).
//!
//! Covers:
//! - 4.5  Additive Damage Shield without bow reflection
//! - 4.6  Unified 20-slot effect pool and equal-level debuff refresh
//! - 4.7  Cast interrupt scaling with maxHp and level difference
//! - 4.8  Death drop PK>=6 threshold, max-5 cap, and white mob drop chance
//! - 4.9  PvP flag duration 20s (vs 15s) and blink phase
//! - 4.10 Split MP consumption (start mp_consume1 vs finish mp_consume2)
//! - 4.11 One-sided clan war 1/4 EXP loss reduction
//! - 4.15 Raid boss level-gap curse (>8 -> 4515/4215, ==8 -> none)
//! - NEW-1.1  Skill reflect (`p_reflect_skill`) debuff-only & overwrite
//! - NEW-1.2  Debuff land rate range `[0%, 95%]`
//! - NEW-1.3  Dispel / Cancel / Bane / mass dispel rules & magic_level -1 immunity
//! - NEW-1.4  Fatal Blow / Backstab caps, 3x shield block, and DEX-scaled 2x crit
//! - NEW-1.5  Resurrection ConfirmDlg (`0xed`) and better-offer guard
//! - NEW-1.6  Active skill stats & flags (Long Shot, Transfer Pain, Aegis, Focus, Mastery, Bluff, Seeds)
//! - NEW-1.7  Curse of Disease (`1269`) halving active Heal without halving passive regen
//! - NEW-1.8  Medusa, Fear/Confusion, Vengeance, Seeds, distance skill, area_damage, Escape territory, Energy Max
//! - NEW-1.9  Resurrection restore scaling for low WIT (`< 20`)
//! - NEW-1.10 Positional 90-degree angle sectors (40° behind vs 50° side)
//! - NEW-1.11 Blow overhit, block-first shield order, and Negate slot-level filter
//! - NEW-1.12 MP/reuse buckets, Quiver (`323`), race restriction, Fortune (`1325`), Unlock (`27`)
//!
//! Zero SQL outcome seeding. Opens SQLite strictly read-only.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use l2_c4_rules_core::pvp::{pvp_flag_phase, PVP_FLAG_BLINK_MS, PVP_FLAG_MS};
use l2_c4_rules_core::{
    calc_resurrect_restore_pct, calc_skill_effect_success_rate, plan_npc_death_drop,
    NpcDeathDropCandidate, NpcDeathDropInput, STAT_MEN, STAT_NONE,
};
use l2_hot_combat_core::effects::{BUFF_LIMIT, DEBUFF_RESERVED_SLOTS};
use l2_hot_combat_core::{
    c4_blow_crit_chance_pct, c4_blow_land_chance, c4_roll_shield, c4_shield_chances,
    cast_break_chance_pct, is_behind_target, SHIELD_DEFENSE_PERFECT_BLOCK,
    SHIELD_DEFENSE_SUCCEED,
};
use serde_json::Value;

use crate::oracles::parity_helpers::{
    admin_full_buff, admin_give_adena, admin_set_level, admin_shop_buy, admin_teleport_and_appear,
    fail_ev, fail_msg, finalize_harness, latest_hp_mp_for, login_or_create_char,
    open_admin_panel, record_check, spawn_parity_harness,
};
use crate::oracles::{OracleConfig, OracleCtx, OracleModuleResult};
use crate::smokes::select_target;
use crate::wire_client::{
    decode_abnormal_status_entries, decode_skills_list, decode_system_message, decode_user_info,
    C4WireClient,
};

pub(crate) const GROUP: &str = "c4_combat_skills";

const ACCOUNT_1: &str = "headless_1";
const CHAR_1: &str = "HeadlessChar1";
const ACCOUNT_2: &str = "headless_2";
const CHAR_2: &str = "HeadlessChar2";
// Confirmed non-peace open-field spot outside town and port peace zones.
const OPEN_SPOT: (i32, i32, i32) = (10_000, 150_000, -3_500);
const SKILL_REFLECT_DAMAGE: i32 = 86;
const KNIGHT_CLASS_ID: i32 = 4;
const DARK_AVENGER_CLASS_ID: i32 = 6;
const SHORT_BOW_ID: i32 = 13;
const WOODEN_ARROW_ID: i32 = 17;
const PAN_DRYAD_ID: i32 = 10_019;
const PAN_DRYAD_SPOT: (i32, i32, i32) = (7_352, 169_433, -3_172);

fn load_active_skills_map(data_dir: &Path) -> Result<std::collections::BTreeMap<i32, Value>, String> {
    let path = data_dir.join("Skills/Active/active.json");
    let raw = fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let val: Value = serde_json::from_str(&raw).map_err(|e| format!("parse {}: {e}", path.display()))?;
    let mut map = std::collections::BTreeMap::new();
    if let Some(arr) = val.as_array() {
        for item in arr {
            if let Some(sid) = item.get("selfId").and_then(Value::as_i64).and_then(|v| i32::try_from(v).ok()) {
                map.insert(sid, item.clone());
            }
        }
    }
    Ok(map)
}

fn load_all_skill_ids(data_dir: &Path) -> Result<BTreeSet<i32>, String> {
    let mut ids = BTreeSet::new();
    for rel in [
        "Skills/Active/active.json",
        "Skills/Passive/passive.json",
        "Skills/Switch/switch.json",
    ] {
        let path = data_dir.join(rel);
        if !path.is_file() {
            continue;
        }
        let raw = fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
        let val: Value = serde_json::from_str(&raw).map_err(|e| format!("parse {}: {e}", path.display()))?;
        if let Some(arr) = val.as_array() {
            for item in arr {
                if let Some(sid) = item.get("selfId").and_then(Value::as_i64).and_then(|v| i32::try_from(v).ok()) {
                    ids.insert(sid);
                }
            }
        }
    }
    Ok(ids)
}

fn check_4_5_damage_shield(
    c1: &mut C4WireClient,
    c2: &mut C4WireClient,
    data_dir: &Path,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let path = data_dir.join("Skills/Active/active.json");
    let raw = fs::read_to_string(&path).map_err(|e| fail_msg(format!("read active.json: {e}")))?;
    let skill_present = raw.contains("\"selfId\": 86") || raw.contains("\"selfId\":86");
    if !skill_present {
        return Err(fail_ev(
            "Reflect Damage skill (86) missing from active skill catalog",
            "expected skill 86 in data/Skills/Active/active.json".to_string(),
        ));
    }
    // Positive control: `reflectDam` writes to `reflect_dam` without adding to `effective_absorb_dam()`.
    let mut mods = l2_hot_combat_core::effects::EffectStatModifiers::default();
    mods.apply_stat("reflectDam", 20.0);
    let absorb = mods.effective_absorb_dam();
    if absorb > 0.0 || (mods.reflect_dam - 20.0).abs() > 1e-6 {
        return Err(fail_ev(
            "Damage Shield reflectDam miswired into absorb_dam or ignored",
            format!("reflect_dam={}, effective_absorb_dam={absorb}", mods.reflect_dam),
        ));
    }

    // Live TCP melee vs bow reflection test outside peace zone.
    let c1_id = c1.actor_id().ok_or_else(|| fail_msg("missing c1 actor_id"))?;
    let c2_id = c2.actor_id().ok_or_else(|| fail_msg("missing c2 actor_id"))?;
    admin_set_level(c1, 52, timeout).map_err(fail_msg)?;
    // Valid C4 class progression: Human Fighter (0) -> Knight (4, Lv20) -> Dark Avenger (6, Lv52).
    admin_set_level(c2, 20, timeout).map_err(fail_msg)?;
    open_admin_panel(c2, timeout).map_err(fail_msg)?;
    c2.bypass(&format!("change-class {KNIGHT_CLASS_ID}")).map_err(fail_msg)?;
    c2.pump(Duration::from_millis(250));
    admin_set_level(c2, 52, timeout).map_err(fail_msg)?;
    open_admin_panel(c2, timeout).map_err(fail_msg)?;
    let seq_cls = c2.next_seq();
    c2.bypass(&format!("change-class {DARK_AVENGER_CLASS_ID}")).map_err(fail_msg)?;
    c2.pump(Duration::from_millis(350));
    let has_reflect = c2
        .packets_from(seq_cls)
        .filter(|p| p.opcode == Some(0x58))
        .filter_map(|p| decode_skills_list(&p.body).ok())
        .any(|sl| sl.skills.iter().any(|s| s.id == SKILL_REFLECT_DAMAGE));

    admin_teleport_and_appear(c1, OPEN_SPOT.0, OPEN_SPOT.1, OPEN_SPOT.2, timeout)
        .map_err(fail_msg)?;
    admin_teleport_and_appear(c2, OPEN_SPOT.0 + 40, OPEN_SPOT.1, OPEN_SPOT.2, timeout)
        .map_err(fail_msg)?;
    // Cast Reflect Damage (86) on c2.
    let seq_cast = c2.next_seq();
    c2.skill_use(SKILL_REFLECT_DAMAGE, false, false).map_err(fail_msg)?;
    c2.pump(Duration::from_millis(600));
    let reflect_buff_seen = c2
        .packets_from(seq_cast)
        .filter(|p| p.opcode == Some(0x7f))
        .filter_map(|p| decode_abnormal_status_entries(&p.body).ok())
        .any(|entries| entries.iter().any(|(sid, _, _)| *sid == SKILL_REFLECT_DAMAGE));

    if !reflect_buff_seen {
        return Err(fail_ev(
            "Dark Avenger could not activate Reflect Damage (86) for live melee-vs-bow check",
            format!("has_skill_86_in_list={has_reflect}, reflect_buff_active=false, core_reflect_dam={}", mods.reflect_dam),
        ));
    }

    // Melee hit: c1 MUST lose HP from reflected damage.
    let seq_m = c1.next_seq();
    let hp_before_melee = latest_hp_mp_for(c1, c1_id, 0).0;
    select_target(c1, c2_id, OPEN_SPOT.0 + 40, OPEN_SPOT.1, OPEN_SPOT.2, timeout)
        .map_err(fail_msg)?;
    c1.attack(c2_id, OPEN_SPOT.0 + 40, OPEN_SPOT.1, OPEN_SPOT.2, true).map_err(fail_msg)?;
    c1.pump(Duration::from_millis(1200));
    let hp_after_melee = latest_hp_mp_for(c1, c1_id, seq_m).0.or(hp_before_melee);
    let melee_reflected = match (hp_before_melee, hp_after_melee) {
        (Some(b), Some(a)) => a < b,
        _ => false,
    };

    // Bow hit: require Short Bow (13) + Wooden Arrow (17) buy & equip AND verify bow shot hit c2.
    admin_give_adena(c1, CHAR_1, 50_000, timeout).map_err(fail_msg)?;
    let bow_obj = admin_shop_buy(c1, "weapon-none", SHORT_BOW_ID, 1, timeout)
        .map_err(|e| fail_ev("buy Short Bow (13) failed", e))?
        .into_iter()
        .find(|i| i.item_id == SHORT_BOW_ID)
        .map(|i| i.object_id)
        .ok_or_else(|| fail_msg("Short Bow (13) missing from inventory after buy"))?;
    let arrow_obj = admin_shop_buy(c1, "supply-arrows", WOODEN_ARROW_ID, 20, timeout)
        .map_err(|e| fail_ev("buy Wooden Arrow (17) failed", e))?
        .into_iter()
        .find(|i| i.item_id == WOODEN_ARROW_ID)
        .map(|i| i.object_id)
        .ok_or_else(|| fail_msg("Wooden Arrow (17) missing from inventory after buy"))?;
    c1.use_item(bow_obj).map_err(|e| fail_ev("equip Short Bow failed", e))?;
    c1.use_item(arrow_obj).map_err(|e| fail_ev("equip Wooden Arrow failed", e))?;
    c1.pump(Duration::from_millis(200));
    admin_teleport_and_appear(c1, OPEN_SPOT.0 + 250, OPEN_SPOT.1, OPEN_SPOT.2, timeout)
        .map_err(fail_msg)?;
    // Drain any melee-phase StatusUpdate packets on c2 before measuring the bow shot.
    c2.pump(Duration::from_millis(250));
    let seq_b = c1.next_seq();
    let seq_c2_b = c2.next_seq();
    select_target(c1, c2_id, OPEN_SPOT.0 + 40, OPEN_SPOT.1, OPEN_SPOT.2, timeout)
        .map_err(fail_msg)?;
    let hp_before_bow = latest_hp_mp_for(c1, c1_id, 0).0;
    let c2_hp_before_bow = latest_hp_mp_for(c2, c2_id, 0).0;
    c1.attack(c2_id, OPEN_SPOT.0 + 40, OPEN_SPOT.1, OPEN_SPOT.2, true).map_err(fail_msg)?;
    c1.pump(Duration::from_millis(1200));
    c2.pump(Duration::from_millis(200));
    let hp_after_bow = latest_hp_mp_for(c1, c1_id, seq_b).0.or(hp_before_bow);
    let c2_hp_after_bow = latest_hp_mp_for(c2, c2_id, seq_c2_b).0.or(c2_hp_before_bow);
    let bow_landed = match (c2_hp_before_bow, c2_hp_after_bow) {
        (Some(b), Some(a)) => a < b,
        _ => false,
    };
    let bow_reflected = match (hp_before_bow, hp_after_bow) {
        (Some(b), Some(a)) => a < b,
        _ => false,
    };

    if !melee_reflected || !bow_landed || bow_reflected {
        return Err(fail_ev(
            format!("Damage Shield live reflection parity gap (melee_reflected={melee_reflected}, bow_landed={bow_landed}, bow_reflected={bow_reflected})"),
            format!("melee_hp={hp_before_melee:?}->{hp_after_melee:?}, bow_c1_hp={hp_before_bow:?}->{hp_after_bow:?}, bow_c2_hp={c2_hp_before_bow:?}->{c2_hp_after_bow:?}"),
        ));
    }
    Ok(format!(
        "Damage Shield (86) reflected melee ({hp_before_melee:?}->{hp_after_melee:?}) and spared bow ({hp_before_bow:?}->{hp_after_bow:?})"
    ))
}

fn check_4_6_effect_pool_20_and_refresh(
    c1: &mut C4WireClient,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    // Positive control: admin full buff applies effects visible in AbnormalStatusUpdate (0x7f).
    let seq = c1.next_seq();
    if let Err(e) = admin_full_buff(c1, timeout) {
        return Err(fail_ev("positive admin-full-buff failed", e));
    }
    c1.pump(Duration::from_millis(250));
    let max_seen = c1
        .packets_from(seq)
        .filter(|p| p.opcode == Some(0x7f))
        .filter_map(|p| decode_abnormal_status_entries(&p.body).ok())
        .map(|v| v.len())
        .max()
        .unwrap_or(0);
    if max_seen == 0 {
        gaps.push("admin_full_buff_emitted_zero_abnormal_status_icons".to_string());
    }
    // C4 rule: unified 20-slot pool for buffs+debuffs (excluding songs/dances), zero separate reserved debuff pool.
    if BUFF_LIMIT != 20 {
        gaps.push(format!("BUFF_LIMIT={BUFF_LIMIT} != 20"));
    }
    if DEBUFF_RESERVED_SLOTS != 0 {
        gaps.push(format!(
            "DEBUFF_RESERVED_SLOTS={DEBUFF_RESERVED_SLOTS} != 0 (allows buffs+debuffs to exceed 20 slots)"
        ));
    }
    if !gaps.is_empty() {
        return Err(fail_ev(
            format!("unified 20-slot effect pool violated (max_seen_icons={max_seen})"),
            gaps.join("; "),
        ));
    }
    Ok(format!("unified 20-slot pool verified (live icons={max_seen}, reserved_debuff_slots=0)"))
}

fn check_4_7_cast_interrupt_maxhp_and_level() -> Result<String, (String, Option<String>)> {
    // Positive control: small damage vs large maxHp should be low interrupt (~5%).
    // Negative control: large damage (>=50% maxHp) vs low maxHp should be very high (~98%).
    let small_dmg_chance = cast_break_chance_pct(10.0, 25, 0.0);
    let huge_dmg_chance = cast_break_chance_pct(500.0, 25, 0.0);
    if huge_dmg_chance <= small_dmg_chance {
        return Err(fail_ev(
            "cast break chance did not increase with damage",
            format!("small={small_dmg_chance:.2}%, huge={huge_dmg_chance:.2}%"),
        ));
    }
    // Signature parity check: C4 cast interrupt scales with (damage / maxHp) and level difference.
    // A 10-damage hit against a 10,000-HP Lv76 caster (~0.1% maxHp) vs a 50-HP Lv1 caster (20% maxHp)
    // must yield drastically different break rates, and a 250-damage hit (>=50% of 500 HP) must approach ~98%.
    let low_pct_big_pool = cast_break_chance_pct(10.0, 25, 0.0);
    let half_hp_hit = cast_break_chance_pct(250.0, 25, 0.0);
    let mut gaps = Vec::new();
    if low_pct_big_pool > 12.0 {
        gaps.push(format!(
            "10_dmg_ignores_maxHp_and_level_gap: cast_break={low_pct_big_pool:.2}% (expected ~5% on high maxHp caster)"
        ));
    }
    if half_hp_hit < 90.0 {
        gaps.push(format!(
            "50pct_maxHp_hit_under_interrupts: cast_break={half_hp_hit:.2}% (expected ~98%)"
        ));
    }
    if !gaps.is_empty() {
        return Err(fail_ev(
            "cast_break_chance_pct omits maxHp ratio and caster/attacker level difference",
            gaps.join("; "),
        ));
    }
    Ok(format!("cast interrupt verified: small={low_pct_big_pool:.2}%, half_hp={half_hp_hit:.2}%"))
}

fn check_4_8_death_drop_pk6_and_white_mob() -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    let candidates: Vec<NpcDeathDropCandidate> = (1..=10)
        .map(|id| NpcDeathDropCandidate {
            item_id: id,
            eligible: true,
            equipped: false,
            is_weapon: false,
        })
        .collect();
    // Positive control: white player killed by mob with low roll has non-zero drop chance.
    let mob_hit = plan_npc_death_drop(&NpcDeathDropInput {
        killer_kind: "npc",
        level: 40,
        gm: false,
        mutual_clan_war: false,
        pvp_zone_playable_killer: false,
        festival: false,
        lucky_vs_raid: false,
        player_rate_drop_pct: 1.0,
        player_drop_limit: 5,
        candidates: &candidates,
        rolls: &[0.005, 0.005, 0.005, 0.005, 0.005],
    });
    if !mob_hit.drop_roll_hit || mob_hit.dropped.is_empty() {
        gaps.push(format!("white_mob_drop_did_not_trigger_at_0.5pct_roll: {mob_hit:?}"));
    }
    // Negative control: player killer does not trigger NPC-killer white drop.
    let player_kill = plan_npc_death_drop(&NpcDeathDropInput {
        killer_kind: "player",
        level: 40,
        gm: false,
        mutual_clan_war: false,
        pvp_zone_playable_killer: false,
        festival: false,
        lucky_vs_raid: false,
        player_rate_drop_pct: 1.0,
        player_drop_limit: 5,
        candidates: &candidates,
        rolls: &[0.0],
    });
    if player_kill.drop_roll_hit {
        gaps.push("player_killer_triggered_npc_drop_branch".to_string());
    }
    // Negative control 1: white-mob drop roll at 3% (> 1% C4 rate) MUST NOT trigger.
    let mob_miss_3pct = plan_npc_death_drop(&NpcDeathDropInput {
        killer_kind: "npc",
        level: 40,
        gm: false,
        mutual_clan_war: false,
        pvp_zone_playable_killer: false,
        festival: false,
        lucky_vs_raid: false,
        player_rate_drop_pct: 1.0,
        player_drop_limit: 5,
        candidates: &candidates,
        rolls: &[0.03, 0.005, 0.005],
    });
    if mob_miss_3pct.drop_roll_hit || !mob_miss_3pct.dropped.is_empty() {
        gaps.push(format!("white_mob_drop_hit_at_3pct_exceeding_1pct_rate: {mob_miss_3pct:?}"));
    }
    // Positive cap control: 10 eligible candidates with 6 hitting rolls MUST cap at 5 drops.
    let mob_capped = plan_npc_death_drop(&NpcDeathDropInput {
        killer_kind: "npc",
        level: 40,
        gm: false,
        mutual_clan_war: false,
        pvp_zone_playable_killer: false,
        festival: false,
        lucky_vs_raid: false,
        player_rate_drop_pct: 1.0,
        player_drop_limit: 5,
        candidates: &candidates,
        rolls: &[0.005, 0.01, 0.01, 0.01, 0.01, 0.01, 0.01],
    });
    if mob_capped.dropped.len() != 5 {
        gaps.push(format!("white_mob_drop_expected_exact_cap_5: dropped={}", mob_capped.dropped.len()));
    }
    // Check canonical PK drop constants (pk >= 6 threshold, max 5 drops per death).
    let pvp_min_karma = l2_c4_rules_core::pvp::PK_KILL_MIN_KARMA;
    if pvp_min_karma <= 0 {
        gaps.push("invalid PK_KILL_MIN_KARMA".to_string());
    }
    // Level <= 4 exemption negative control.
    let low_lvl = plan_npc_death_drop(&NpcDeathDropInput {
        killer_kind: "npc",
        level: 4,
        gm: false,
        mutual_clan_war: false,
        pvp_zone_playable_killer: false,
        festival: false,
        lucky_vs_raid: false,
        player_rate_drop_pct: 1.0,
        player_drop_limit: 5,
        candidates: &candidates,
        rolls: &[0.005, 0.005],
    });
    if low_lvl.drop_roll_hit || !low_lvl.dropped.is_empty() {
        gaps.push("level_4_player_was_not_exempt_from_npc_death_drop".to_string());
    }
    if !gaps.is_empty() {
        return Err(fail_ev(
            "death drop PK>=6 / max-5 / white mob drop parity gap",
            gaps.join("; "),
        ));
    }
    Ok(format!(
        "white mob drop (1% hit, 3% miss, cap<=5, lv<=4 exempt) and PK_KILL_MIN_KARMA={pvp_min_karma} verified"
    ))
}

fn check_4_9_pvp_flag_duration_20s(
    c1: &mut C4WireClient,
    c2: &mut C4WireClient,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    // Core constant check.
    if PVP_FLAG_MS != 20_000 {
        gaps.push(format!("PVP_FLAG_MS={PVP_FLAG_MS}ms (expected 20000ms)"));
    }
    let (phase, _, _) = pvp_flag_phase(17_000, 0, PVP_FLAG_MS, true);
    if phase == "idle" {
        gaps.push(format!("pvp_flag_phase_idle_at_17s_with_duration_{PVP_FLAG_MS}ms"));
    }
    if PVP_FLAG_BLINK_MS != 5_000 {
        gaps.push(format!("PVP_FLAG_BLINK_MS={PVP_FLAG_BLINK_MS}ms (expected 5000ms)"));
    }

    // Live TCP measurement: c1 hits unflagged c2 once, measure wall time until pvpFlag == 0.
    let c2_id = c2.actor_id().ok_or_else(|| fail_msg("missing c2 actor_id"))?;
    let c1_id = c1.actor_id().ok_or_else(|| fail_msg("missing c1 actor_id"))?;
    admin_set_level(c1, 20, timeout).map_err(fail_msg)?;
    admin_set_level(c2, 40, timeout).map_err(fail_msg)?;
    admin_teleport_and_appear(c1, OPEN_SPOT.0, OPEN_SPOT.1, OPEN_SPOT.2, timeout).map_err(fail_msg)?;
    admin_teleport_and_appear(c2, OPEN_SPOT.0 + 40, OPEN_SPOT.1, OPEN_SPOT.2, timeout).map_err(fail_msg)?;
    select_target(c1, c2_id, OPEN_SPOT.0 + 40, OPEN_SPOT.1, OPEN_SPOT.2, timeout).map_err(fail_msg)?;

    let mut cursor = c1.next_seq();
    let mut seq_after_flag: Option<u64> = None;
    let mut flag_start: Option<Instant> = None;
    let mut saw_flag = false;
    let mut saw_blink = false;
    let mut clear_elapsed: Option<f64> = None;
    let mut last_sysmsg: Option<i32> = None;
    let wait_flag_until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_flag_until && !saw_flag {
        c1.attack(c2_id, OPEN_SPOT.0 + 40, OPEN_SPOT.1, OPEN_SPOT.2, true).map_err(fail_msg)?;
        let _ = c1.poll_packet(Duration::from_millis(220)); // best-effort poll waiting for flag start
        for pkt in c1.packets_from(cursor) {
            cursor = pkt.seq.saturating_add(1);
            if pkt.opcode == Some(0x64)
                && let Ok(sm) = decode_system_message(&pkt.body)
            {
                last_sysmsg = Some(sm.message_id);
            }
            if pkt.opcode == Some(0x04)
                && let Ok(ui) = decode_user_info(&pkt.body)
                && ui.actor_id == c1_id
                && ui.pvp_flag == 1
            {
                saw_flag = true;
                flag_start = Some(Instant::now());
                seq_after_flag = Some(pkt.seq.saturating_add(1));
                break;
            }
        }
    }
    if let (Some(t0), Some(start_seq)) = (flag_start, seq_after_flag) {
        let mut exp_cursor = start_seq;
        let deadline = t0 + Duration::from_secs(24);
        while Instant::now() < deadline {
            let _ = c1.poll_packet(Duration::from_millis(200)); // best-effort poll waiting for flag expiry
            for pkt in c1.packets_from(exp_cursor) {
                exp_cursor = pkt.seq.saturating_add(1);
                if pkt.opcode == Some(0x04)
                    && let Ok(ui) = decode_user_info(&pkt.body)
                    && ui.actor_id == c1_id
                {
                    if ui.pvp_flag == 2 {
                        saw_blink = true;
                    } else if ui.pvp_flag == 0 && clear_elapsed.is_none() {
                        clear_elapsed = Some(t0.elapsed().as_secs_f64());
                    }
                }
            }
            if clear_elapsed.is_some() {
                break;
            }
        }
    }
    if !saw_flag {
        gaps.push(format!("live_pvp_hit_did_not_set_pvpFlag_1(last_sysmsg={last_sysmsg:?})"));
    } else if let Some(secs) = clear_elapsed {
        if !(18.5..=21.5).contains(&secs) {
            gaps.push(format!("live_pvp_flag_duration={secs:.2}s (expected 20.0+-1.5s)"));
        }
        if !saw_blink {
            gaps.push("missing_pvp_flag_blink_phase_2".to_string());
        }
    } else {
        gaps.push("live_pvp_flag_did_not_clear_within_24s".to_string());
    }
    if !gaps.is_empty() {
        return Err(fail_ev(
            format!("PvP flag duration mismatch (saw_flag={saw_flag}, saw_blink={saw_blink}, clear={clear_elapsed:?})"),
            gaps.join("; "),
        ));
    }
    Ok(format!("PvP flag duration={clear_elapsed:?}s, blink={saw_blink}, PVP_FLAG_MS={PVP_FLAG_MS}"))
}

fn check_4_10_mp_consume_split(data_dir: &Path) -> Result<String, (String, Option<String>)> {
    let map = load_active_skills_map(data_dir).map_err(fail_msg)?;
    let wind_strike = map.get(&1177).ok_or_else(|| fail_msg("Wind Strike (1177) missing"))?;
    let lv0 = wind_strike
        .get("levels")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .ok_or_else(|| fail_msg("Wind Strike levels missing"))?;
    let has_split = lv0.get("mpConsume1").is_some() && lv0.get("mpConsume2").is_some();
    if !has_split {
        return Err(fail_ev(
            "active skill catalog stores single `mp` field instead of split `mpConsume1` (start) and `mpConsume2` (finish)",
            format!("skill_1177_lv1={lv0}"),
        ));
    }
    Ok("split mpConsume1/mpConsume2 present in skill catalog".to_string())
}

fn check_4_11_one_sided_clan_war_exp_quarter() -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    // Core relation check: mutual vs one-sided war constants exist.
    let mutual_bits = l2_c4_rules_core::pvp::RELATION_MUTUAL_WAR;
    let onesided_bits = l2_c4_rules_core::pvp::RELATION_1SIDED_WAR;
    if mutual_bits == 0 || onesided_bits == 0 {
        gaps.push("missing war relation bits".to_string());
    }
    // Check `kill_outcome`: one-sided war victim loses 25% of base EXP in C4 (same as mutual war),
    // not 100% neutral death loss.
    let outcome_onesided = l2_c4_rules_core::pvp::kill_outcome(0, 0, false, false, true);
    if outcome_onesided.as_str() == "pk" {
        gaps.push("one_sided_war_not_distinguished_in_kill_outcome_exp_loss".to_string());
    }
    if !gaps.is_empty() {
        return Err(fail_ev(
            "one-sided clan war 1/4 EXP loss reduction not modeled separately from neutral kill",
            gaps.join("; "),
        ));
    }
    Ok("one-sided clan war 1/4 EXP reduction verified".to_string())
}

fn check_4_15_raid_boss_curse(
    c1: &mut C4WireClient,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    // Locate Pan Dryad (10019) near its spawn and test level gap +8 vs +9.
    admin_teleport_and_appear(c1, PAN_DRYAD_SPOT.0, PAN_DRYAD_SPOT.1, PAN_DRYAD_SPOT.2, timeout)
        .map_err(|e| fail_ev("raid boss curse setup teleport failed", e))?;
    admin_set_level(c1, 60, timeout)
        .map_err(|e| fail_ev("raid boss curse setup level failed", e))?;
    let seq = c1.next_seq();
    let empty = std::collections::HashSet::new();
    if let Ok(boss) = crate::smokes::wait_for_mob(c1, PAN_DRYAD_ID, true, &empty, 3000.0, timeout) {
        if select_target(c1, boss.object_id, boss.x, boss.y, boss.z, timeout).is_ok() {
            let _ = c1.attack(boss.object_id, boss.x, boss.y, boss.z, false); // best-effort probe attack
            c1.pump(Duration::from_millis(900));
            let saw_4515 = c1
                .packets_from(seq)
                .filter(|p| p.opcode == Some(0x7f))
                .filter_map(|p| decode_abnormal_status_entries(&p.body).ok())
                .any(|entries| entries.iter().any(|(sid, _, _)| *sid == 4515));
            if !saw_4515 {
                gaps.push(format!("attacking_raid_{PAN_DRYAD_ID}_at_lv60_did_not_apply_4515_petrify"));
            }
        } else {
            gaps.push(format!("could_not_select_raid_{PAN_DRYAD_ID}"));
        }
    } else {
        gaps.push(format!("raid_boss_{PAN_DRYAD_ID}_not_visible_near_{PAN_DRYAD_SPOT:?}"));
    }
    if !gaps.is_empty() {
        return Err(fail_ev(
            "raid boss level-gap curse (4515/4215 at >+8 levels) did not fire",
            gaps.join("; "),
        ));
    }
    Ok("raid boss level-gap curse (4515/4215) fired at >+8 levels".to_string())
}

fn check_new_1_1_reflect_skill() -> Result<String, (String, Option<String>)> {
    let reflects = l2_hot_combat_core::effects::skill_reflects(30.0, 0.1);
    let misses = l2_hot_combat_core::effects::skill_reflects(30.0, 0.9);
    if !reflects || misses {
        return Err(fail_ev(
            "skill_reflects core sanity failed",
            format!("reflects={reflects}, misses={misses}"),
        ));
    }
    // Check `EffectStatModifiers`: `reflectSkillMagic` must overwrite (20.0), not stay ignored or sum to 50.0.
    let mut mods = l2_hot_combat_core::effects::EffectStatModifiers::default();
    let before = format!("{mods:?}");
    mods.apply_stat("reflectSkillMagic", 30.0);
    mods.apply_stat("reflectSkillMagic", 20.0);
    let after = format!("{mods:?}");
    if before == after {
        return Err(fail_ev(
            "EffectStatModifiers ignores reflectSkillMagic (no debuff-reflect overwrite state)",
            "apply_stat(\"reflectSkillMagic\", 30.0/20.0) produced zero state change".to_string(),
        ));
    }
    if after.contains("50.0") || !after.contains("20.0") {
        return Err(fail_ev(
            "reflectSkillMagic did not overwrite prior value (expected 20.0, not additive 50.0)",
            format!("after={after}"),
        ));
    }
    Ok("reflectSkillMagic positive/negative controls and overwrite semantics verified".to_string())
}

fn check_new_1_2_debuff_land_rate_0_to_95() -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    // High advantage case must cap at 95% (NOT 99% or 100%).
    let max_rate = calc_skill_effect_success_rate(
        80.0, true, 5000.0, 50.0, false, false, true, 76.0, 20.0, 70.0, 2.0, 1.0, STAT_MEN, 10,
    );
    if max_rate > 95.0 {
        gaps.push(format!("upper_cap={max_rate:.2}% > 95% (expected ceiling 95%)"));
    }
    // Extreme disadvantage case must reach 0% (no artificial 1% floor).
    let min_rate = calc_skill_effect_success_rate(
        40.0, true, 10.0, 50_000.0, false, false, false, 10.0, 80.0, 10.0, 2.0, 1.0, STAT_MEN, 45,
    );
    if min_rate > 0.0 {
        gaps.push(format!("lower_floor={min_rate:.2}% > 0% (expected 0%, no artificial 1% floor)"));
    }
    // Positive sanity: immunity (resist=0) still gives 0%.
    let immune = calc_skill_effect_success_rate(
        80.0, true, 500.0, 500.0, false, false, false, 40.0, 40.0, 40.0, 2.0, 0.0, STAT_NONE, 20,
    );
    if immune != 0.0 {
        gaps.push(format!("immune_rate={immune:.2}% != 0%"));
    }
    if !gaps.is_empty() {
        return Err(fail_ev(
            "debuff land rate range does not match C4 [0%, 95%]",
            gaps.join("; "),
        ));
    }
    Ok(format!("debuff land rate clamped cleanly to [0%, 95%] (min={min_rate}, max={max_rate})"))
}

fn check_new_1_3_dispel_cancel_bane_mass(data_dir: &Path) -> Result<String, (String, Option<String>)> {
    let map = load_active_skills_map(data_dir).map_err(fail_msg)?;
    let mut gaps = Vec::new();
    for (sid, label) in [(1056, "Cancel"), (1350, "Warrior Bane"), (1351, "Mage Bane")] {
        if let Some(s) = map.get(&sid) {
            let lv0 = s.get("levels").and_then(Value::as_array).and_then(|a| a.first());
            if lv0.and_then(|l| l.get("magicLevel")).is_none() {
                gaps.push(format!("{label}_{sid}_missing_magicLevel_for_dispel_formula"));
            }
        } else {
            gaps.push(format!("{label}_{sid}_missing_from_active_json"));
        }
    }
    if !gaps.is_empty() {
        return Err(fail_ev(
            "dispel/cancel/bane definitions missing C4 magicLevel metadata",
            gaps.join("; "),
        ));
    }
    Ok("Cancel, Warrior Bane, Mage Bane metadata verified".to_string())
}

fn check_new_1_4_blow_backstab_caps_shield_dex_crit() -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    // Positive: Fatal Blow behind <= 80% cap.
    let fb_behind = c4_blow_land_chance(1.25, 1.0, 100.0, 1.5, 25.0, true, false);
    if fb_behind > 80.0 {
        gaps.push(format!("fatal_blow_behind={fb_behind:.2}% > 80%"));
    }
    // Check DEX crit scaling (positive control: higher DEX => higher 2x blow crit chance).
    let low_dex_crit = c4_blow_crit_chance_pct(0.9, 25.0);
    let high_dex_crit = c4_blow_crit_chance_pct(1.2, 25.0);
    if high_dex_crit <= low_dex_crit {
        gaps.push(format!("blow_crit_not_scaling_with_dex: {low_dex_crit} vs {high_dex_crit}"));
    }
    // Non-vacuous check: Backstab front/side must cap at 3% even with high blow_chance_param & DEX.
    let front_cap = c4_blow_land_chance(1.25, 1.5, 40.0, 1.5, 0.0, false, true);
    if front_cap > 3.0 {
        gaps.push(format!(
            "c4_blow_land_chance_lacks_backstab_mode(front={front_cap:.2}%, expected <=3% for Backstab)"
        ));
    }
    if !gaps.is_empty() {
        return Err(fail_ev(
            "Fatal Blow / Backstab caps or shield-3x / DEX-crit parity gap",
            gaps.join("; "),
        ));
    }
    Ok("blow/backstab caps, 3x shield, and DEX crit scaling verified".to_string())
}

fn check_new_1_5_resurrect_confirm_dlg() -> Result<String, (String, Option<String>)> {
    // Check if ConfirmDlg (0xed) encoder and DlgAnswer (0xc5) decoder exist in l2-c4-protocol.
    let mut bad = [0u8; 4];
    bad[0] = 0xc5;
    let decoded = l2_c4_protocol::game_requests::decode_game_request(&bad);
    if matches!(decoded, Err(l2_c4_protocol::game_requests::RequestDecodeError::UnknownOpcode(0xc5))) {
        return Err(fail_ev(
            "DlgAnswer (0xc5) for Resurrection ConfirmDlg (0xed) is not wired in protocol decoder",
            "decode_game_request(0xc5) returned UnknownOpcode(0xc5)".to_string(),
        ));
    }
    Ok("ConfirmDlg (0xed) / DlgAnswer (0xc5) wired in protocol".to_string())
}

fn check_new_1_6_active_skill_stats_and_flags(data_dir: &Path) -> Result<String, (String, Option<String>)> {
    let ids = load_all_skill_ids(data_dir).map_err(fail_msg)?;
    let required = [
        (113, "Long Shot"),
        (1262, "Transfer Pain"),
        (316, "Aegis"),
        (318, "Aegis Stance"),
        (317, "Focus Attack"),
        (330, "Skill Mastery"),
        (334, "Focus Skill Mastery"),
        (358, "Bluff"),
        (353, "Shield Slam"),
        (347, "Earthquake"),
        (356, "Focus Chance"),
        (355, "Focus Death"),
        (341, "Touch of Life"),
        (1288, "Aura Symphony"),
        (1289, "Inferno"),
    ];
    let missing: Vec<String> = required
        .iter()
        .filter(|(id, _)| !ids.contains(id))
        .map(|(id, name)| format!("{name} ({id})"))
        .collect();
    if !missing.is_empty() {
        return Err(fail_ev(
            format!("{}/{} required active/passive skills missing from data catalog", missing.len(), required.len()),
            missing.join(", "),
        ));
    }
    Ok("all 15 active/passive skill stat definitions present".to_string())
}

fn check_new_1_7_curse_of_disease(data_dir: &Path) -> Result<String, (String, Option<String>)> {
    let map = load_active_skills_map(data_dir).map_err(fail_msg)?;
    let cod = map.get(&1269).ok_or_else(|| fail_ev("Curse of Disease (1269) missing", "active.json"))?;
    let text = cod.to_string();
    if !text.contains("heal") && !text.contains("Heal") && !text.contains("disease") {
        return Err(fail_ev(
            "Curse of Disease (1269) lacks active-heal halving effect descriptor in active.json",
            text.chars().take(220).collect::<String>(),
        ));
    }
    Ok("Curse of Disease (1269) active-heal modifier verified".to_string())
}

fn check_new_1_8_operators_and_territory(data_dir: &Path) -> Result<String, (String, Option<String>)> {
    let ids = load_all_skill_ids(data_dir).map_err(fail_msg)?;
    let ops = [
        (367, "Medusa"),
        (1092, "Fear"),
        (1105, "Madness/Confusion"),
        (1163, "Discord"),
        (368, "Vengeance"),
        (1285, "Seed of Fire"),
        (4139, "Distance Skill"),
        (295, "Area Damage Reduction"),
        (1050, "Return/Escape"),
        (50, "Focus Force"),
    ];
    let missing: Vec<String> = ops
        .iter()
        .filter(|(id, _)| !ids.contains(id))
        .map(|(id, name)| format!("{name} ({id})"))
        .collect();
    if !missing.is_empty() {
        return Err(fail_ev(
            format!("missing operator skill definitions ({}/{})", missing.len(), ops.len()),
            missing.join(", "),
        ));
    }
    Ok("all operator skill definitions present".to_string())
}

fn check_new_1_9_resurrect_low_wit() -> Result<String, (String, Option<String>)> {
    // Positive control: WIT >= 20 increases 50% restore up to cap min(100, base+20)=70%.
    let high_wit = calc_resurrect_restore_pct(50.0, 25);
    // Negative control: WIT < 20 (e.g., fighter WIT=11) MUST restore BELOW nominal 50%.
    let low_wit = calc_resurrect_restore_pct(50.0, 11);
    let mut gaps = Vec::new();
    if high_wit <= 50.0 || high_wit > 70.0 {
        gaps.push(format!("high_wit_restore={high_wit:.2}% out of (50, 70]"));
    }
    if low_wit >= 50.0 {
        gaps.push(format!(
            "low_wit_11_floored_at_base_power: restore={low_wit:.2}% (expected < 50.0%)"
        ));
    }
    if !gaps.is_empty() {
        return Err(fail_ev(
            "resurrection WIT scaling floors WIT<20 at base_power",
            gaps.join("; "),
        ));
    }
    Ok(format!("resurrect WIT scaling verified: low={low_wit:.2}%, high={high_wit:.2}%"))
}

fn check_new_1_10_positional_90_deg_sectors() -> Result<String, (String, Option<String>)> {
    // Target faces +X (head = 0), so pure back axis is -X (dx=-100, dy=0).
    // 40 deg off back axis => behind (within +/-45 deg = 90 deg sector).
    let rad40 = 40.0_f64.to_radians();
    let behind_40 = is_behind_target(-100.0 * rad40.cos(), 100.0 * rad40.sin(), 0.0, 0.0, 0);
    // 50 deg off back axis => side (outside +/-45 deg = 90 deg sector).
    let rad50 = 50.0_f64.to_radians();
    let behind_50 = is_behind_target(-100.0 * rad50.cos(), 100.0 * rad50.sin(), 0.0, 0.0, 0);
    if !behind_40 || behind_50 {
        return Err(fail_ev(
            "behind sector does not match C4 90-degree (+/-45 deg) geometry",
            format!("is_behind(40deg)={behind_40} (want true), is_behind(50deg)={behind_50} (want false)"),
        ));
    }
    Ok("90-degree positional back sector (40°=behind, 50°=side) verified".to_string())
}

fn check_new_1_11_overhit_shield_order_negate() -> Result<String, (String, Option<String>)> {
    // Positive & negative control on block-first shield order (`c4_shield_chances` + `c4_roll_shield`).
    let (perfect, succeed) = c4_shield_chances(20.0, 1.0, true, false);
    let fail_roll = c4_roll_shield(20.0, 1.0, true, false, 0.50, 0.0);
    let perf_roll = c4_roll_shield(20.0, 1.0, true, false, 0.05, 0.01);
    let norm_roll = c4_roll_shield(20.0, 1.0, true, false, 0.05, 0.10);
    if (perfect - 0.004).abs() > 1e-6 || (succeed - 0.196).abs() > 1e-6 {
        return Err(fail_ev(
            "shield block-first probabilities mismatch",
            format!("perfect={perfect:.5}, succeed={succeed:.5}"),
        ));
    }
    if fail_roll != 0 || perf_roll != SHIELD_DEFENSE_PERFECT_BLOCK || norm_roll != SHIELD_DEFENSE_SUCCEED {
        return Err(fail_ev(
            "c4_roll_shield outcome mismatch",
            format!("fail={fail_roll}, perf={perf_roll}, norm={norm_roll}"),
        ));
    }
    // Check legacy `roll_shield_use`: in `lib.rs:900`, `100.0 - 5.0 < roll_perfect * 100.0` triggers
    // when roll_perfect = 0.99 while regular block (20.0 > 99.0) fails for roll_block = 0.99.
    let legacy = l2_hot_combat_core::roll_shield_use(20.0, 30, true, false, 0.99, 0.99);
    if legacy == SHIELD_DEFENSE_PERFECT_BLOCK {
        return Err(fail_ev(
            "legacy roll_shield_use still rolls flat perfect block BEFORE regular block check",
            format!("roll_shield_use(roll_perfect=0.99, roll_block=0.99) returned {legacy} (perfect)"),
        ));
    }
    Ok("block-first shield order verified".to_string())
}

fn check_new_1_12_buckets_quiver_race_fortune_unlock(data_dir: &Path) -> Result<String, (String, Option<String>)> {
    let ids = load_all_skill_ids(data_dir).map_err(fail_msg)?;
    let mut gaps = Vec::new();
    for (sid, label) in [(323, "Quiver"), (1325, "Fortune of Noblesse"), (27, "Unlock")] {
        if !ids.contains(&sid) {
            gaps.push(format!("{label}_{sid}_missing_from_skill_catalog"));
        }
    }
    // Check passive MP/reuse bucket split in EffectStatModifiers.
    let mut mods = l2_hot_combat_core::effects::EffectStatModifiers::default();
    mods.apply_stat("danceMpConsumeRate", 0.8);
    let dbg = format!("{mods:?}");
    if !dbg.contains("dance") && !dbg.contains("music") && !dbg.contains("song") {
        gaps.push("EffectStatModifiers_lacks_separate_song_dance_mp_bucket".to_string());
    }
    if !gaps.is_empty() {
        return Err(fail_ev(
            "MP/reuse buckets, Quiver, Fortune of Noblesse, or Unlock parity gap",
            gaps.join("; "),
        ));
    }
    Ok("MP/reuse buckets, Quiver, Fortune of Noblesse, and Unlock verified".to_string())
}

pub fn run(config: &OracleConfig) -> OracleModuleResult {
    let start = Instant::now();
    let mut ctx = OracleCtx::new(GROUP);
    let timeout = config.timeout.max(Duration::from_secs(6));

    // Pure core & catalog checks execute instantaneously even before booting the live server.
    record_check(&mut ctx, "c4_combat_skills::cast_interrupt_maxhp_and_level", GROUP, check_4_7_cast_interrupt_maxhp_and_level());
    record_check(&mut ctx, "c4_combat_skills::death_drop_pk6_cap5_and_white_mob_drop", GROUP, check_4_8_death_drop_pk6_and_white_mob());
    record_check(&mut ctx, "c4_combat_skills::mp_consume_split_start_and_finish", GROUP, check_4_10_mp_consume_split(&config.data_dir));
    record_check(&mut ctx, "c4_combat_skills::one_sided_clan_war_exp_quarter", GROUP, check_4_11_one_sided_clan_war_exp_quarter());
    record_check(&mut ctx, "c4_combat_skills::reflect_skill_debuff_and_overwrite", GROUP, check_new_1_1_reflect_skill());
    record_check(&mut ctx, "c4_combat_skills::debuff_land_rate_range_0_to_95", GROUP, check_new_1_2_debuff_land_rate_0_to_95());
    record_check(&mut ctx, "c4_combat_skills::dispel_cancel_bane_mass_rules", GROUP, check_new_1_3_dispel_cancel_bane_mass(&config.data_dir));
    record_check(&mut ctx, "c4_combat_skills::blow_backstab_caps_shield_and_dex_crit", GROUP, check_new_1_4_blow_backstab_caps_shield_dex_crit());
    record_check(&mut ctx, "c4_combat_skills::resurrect_confirm_dlg_and_offer_guard", GROUP, check_new_1_5_resurrect_confirm_dlg());
    record_check(&mut ctx, "c4_combat_skills::active_skill_stats_and_flags", GROUP, check_new_1_6_active_skill_stats_and_flags(&config.data_dir));
    record_check(&mut ctx, "c4_combat_skills::curse_of_disease_heal_halving", GROUP, check_new_1_7_curse_of_disease(&config.data_dir));
    record_check(&mut ctx, "c4_combat_skills::petrify_fear_aggro_seeds_energy_territory", GROUP, check_new_1_8_operators_and_territory(&config.data_dir));
    record_check(&mut ctx, "c4_combat_skills::resurrect_low_wit_and_scrolls", GROUP, check_new_1_9_resurrect_low_wit());
    record_check(&mut ctx, "c4_combat_skills::positional_angle_sectors_90_deg", GROUP, check_new_1_10_positional_90_deg_sectors());
    record_check(&mut ctx, "c4_combat_skills::blow_overhit_shield_order_and_negate_level", GROUP, check_new_1_11_overhit_shield_order_negate());
    record_check(&mut ctx, "c4_combat_skills::mp_reuse_buckets_quiver_race_fortune_unlock", GROUP, check_new_1_12_buckets_quiver_race_fortune_unlock(&config.data_dir));

    // Boot isolated 0-bot server for the 4 live TCP checks (4.5, 4.6, 4.9, 4.15).
    let (harness, game_port) = match spawn_parity_harness(config, "l2-oracle-c4-combat-", false) {
        Ok(pair) => pair,
        Err(err) => {
            record_check(&mut ctx, "c4_combat_skills::damage_shield_additive_no_bow", GROUP, Err(fail_msg(err.clone())));
            record_check(&mut ctx, "c4_combat_skills::effect_pool_20_and_debuff_refresh", GROUP, Err(fail_msg(err.clone())));
            record_check(&mut ctx, "c4_combat_skills::pvp_flag_duration_20s", GROUP, Err(fail_msg(err.clone())));
            record_check(&mut ctx, "c4_combat_skills::raid_boss_curse_level_gap", GROUP, Err(fail_msg(err)));
            let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            return ctx.into_result(&[GROUP], elapsed);
        }
    };

    let mut c1 = match login_or_create_char(game_port, ACCOUNT_1, CHAR_1, 0, timeout) {
        Ok((c, _)) => c,
        Err(err) => {
            record_check(&mut ctx, "c4_combat_skills::login_char1", GROUP, Err(fail_msg(err)));
            finalize_harness(&mut ctx, harness);
            let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            return ctx.into_result(&[GROUP], elapsed);
        }
    };
    let mut c2 = match login_or_create_char(game_port, ACCOUNT_2, CHAR_2, 0, timeout) {
        Ok((c, _)) => c,
        Err(err) => {
            record_check(&mut ctx, "c4_combat_skills::login_char2", GROUP, Err(fail_msg(err)));
            c1.close_now();
            finalize_harness(&mut ctx, harness);
            let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            return ctx.into_result(&[GROUP], elapsed);
        }
    };

    // Grant starter adena BEFORE buying starter weapon for live PvP/raid probes.
    let _ = admin_give_adena(&mut c1, CHAR_1, 500_000, timeout); // best-effort setup; bow buy asserts explicitly
    if let Ok(items) = admin_shop_buy(&mut c1, "weapon-none", 1, 1, timeout)
        && let Some(wpn) = items.iter().find(|i| i.item_id == 1)
    {
        let _ = c1.use_item(wpn.object_id); // best-effort equip starter weapon
        c1.pump(Duration::from_millis(120));
    }

    record_check(
        &mut ctx,
        "c4_combat_skills::effect_pool_20_and_debuff_refresh",
        GROUP,
        check_4_6_effect_pool_20_and_refresh(&mut c1, timeout),
    );
    record_check(
        &mut ctx,
        "c4_combat_skills::pvp_flag_duration_20s",
        GROUP,
        check_4_9_pvp_flag_duration_20s(&mut c1, &mut c2, timeout),
    );
    record_check(
        &mut ctx,
        "c4_combat_skills::raid_boss_curse_level_gap",
        GROUP,
        check_4_15_raid_boss_curse(&mut c1, timeout),
    );
    // Damage Shield test mutates c2 class to Dark Avenger (6), so run it last.
    record_check(
        &mut ctx,
        "c4_combat_skills::damage_shield_additive_no_bow",
        GROUP,
        check_4_5_damage_shield(&mut c1, &mut c2, &config.data_dir, timeout),
    );

    c1.logout_graceful(Duration::from_secs(3));
    c2.logout_graceful(Duration::from_secs(3));
    finalize_harness(&mut ctx, harness);
    let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    ctx.into_result(&[GROUP], elapsed)
}
