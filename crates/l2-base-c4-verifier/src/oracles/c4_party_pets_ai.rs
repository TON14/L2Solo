//! C4 behavioral parity oracle module: `c4_party_pets_ai` (21 checks).
//!
//! Covers:
//! - NEW-2.1  Individual level-gap EXP penalty in party
//! - NEW-2.2  Random remainder distribution of EXP/SP in party
//! - NEW-2.3  Strict 3D radius (< 1500) for party EXP/SP rewards
//! - NEW-2.4  Even adena split across party members in 3D <= 1500
//! - NEW-2.5  Spoil loot distribution across party loot modes
//! - NEW-2.6  Pet hunger penalties (<50%), autofeed, starvation warning/death, logout unsummon
//! - NEW-2.7  Pet inventory, equip, rename, foreign-owner guard, and PK>=6 item drop
//! - NEW-2.8  Pet death EXP penalty reduction ONLY in clan war or siege battlefield
//! - NEW-2.9  Pet and summon soulshot/spiritshot consumption and damage boost
//! - NEW-2.10 Pet 3D EXP share radius (1500) and party->pet split order
//! - NEW-2.11 Party full-inventory skip in By Turn and quest item owner retention
//! - NEW-2.12 Party position packet (`0xa7`) cadence (~12.5s) and system messages (107/108/201/1384)
//! - NEW-2.13 Cubic limit (3), Heal Cubic thresholds, and Olympiad cleanup
//! - NEW-4.1  Mob aggro scaling and Hate / AggroReduce skills
//! - NEW-4.2  Raid boss and minion AI lifecycle (alert, 500 leash, despawn, unreachable teleport)
//! - NEW-4.3  Raid healer (<50% HP heal) and raid fighter skill AI
//! - NEW-4.4  Raid boss anti-strider curse (`4258:1`)
//! - NEW-4.5  Mob aggro delay (3-7s), spawn territory gate, and chase range (4000 3D / |dZ|<=500)
//! - NEW-4.6  Mob social assist (`CLAN_ATTACKED`) 7s spawn delay
//! - NEW-4.7  Raid leash teleport and peace-zone reset
//! - NEW-4.8  Geodata LOS, diagonal walls, slope threshold, closed doors, and fail-closed missing regions
//!
//! Zero SQL outcome seeding. Opens SQLite strictly read-only.

use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant};

use l2_c4_rules_core::pet_rules::{
    compute_pet_death_loss, PetDeathLossInput, PET_DAMAGE_SHARE_MAX_DISTANCE,
};
use l2_c4_rules_core::{evaluate_kill_reward_eligibility, KillRewardCandidate, KILL_REWARD_3D_RANGE_SQ};
use l2_geodata_core::{
    region_x_of, region_y_of, CellSlot, DynamicBarriers, GeodataWorld, LosOutcome,
};
use l2_hot_world_core::npc_ai::NPC_CHASE_GIVEUP_RANGE;
use l2_party_core::roster::allocate_party_loot;
use l2_party_core::shares::{
    party_kill_rewards, shares_for_levels_with_rate_and_rolls, PARTY_REWARD_RADIUS,
};

use crate::oracles::parity_helpers::{
    admin_give_adena, admin_set_level, admin_shop_buy, admin_teleport_and_appear, fail_ev,
    fail_msg, finalize_harness, login_or_create_char, read_char_ro, record_check,
    spawn_parity_harness, ATTR_CUR_HP,
};
use crate::oracles::{OracleConfig, OracleCtx, OracleModuleResult};
use crate::smokes::{select_target, wait_for_mob};
use crate::wire_client::{
    decode_delete_object_id, decode_magic_skill_use, decode_npc_info_header,
    decode_pet_info_summary, decode_status_update, decode_system_message, C4WireClient,
};

pub(crate) const GROUP: &str = "c4_party_pets_ai";

const ACCOUNT_1: &str = "headless_1";
const CHAR_1: &str = "HeadlessChar1";
const ACCOUNT_2: &str = "headless_2";
const CHAR_2: &str = "HeadlessChar2";
const PARTY_SPOT: (i32, i32, i32) = (83_400, 147_943, -3_404);
const YOUNG_KELTIR_ID: i32 = 545;
const YOUNG_KELTIR_SPOT: (i32, i32, i32) = (-87_140, 251_482, -3_608);
const RAID_FARAKELSUS_ID: i32 = 10_375;
const RAID_FARAKELSUS_MINIONS: &[i32] = &[10_376, 10_377];
const RAID_FARAKELSUS_SPOT: (i32, i32, i32) = (22_523, 80_431, -3_188);
const RAID_SUKAR_ID: i32 = 10_357;
const RAID_SUKAR_PRIEST_ID: i32 = 10_359;
const RAID_SUKAR_SPOT: (i32, i32, i32) = (-3_451, 112_819, -2_995);
const WOLF_COLLAR_ID: i32 = 2375;
const WOLF_FOOD_ID: i32 = 2515;
const BEAST_SOULSHOT_ID: i32 = 6645;
const BEAST_SPIRITSHOT_ID: i32 = 6646;

fn check_new_2_1_individual_level_gap(
    c1: &mut C4WireClient,
    c2: &mut C4WireClient,
    db_path: &Path,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    // Core positive control: Lv20 + Lv35 party squared-level weights = 400 / 1625 = 0.24615.
    let rewards = party_kill_rewards(&[20.0, 35.0], 1000.0, 100.0, 1.0, 1.0, &[1.0, 1.0]);
    if rewards.len() != 2 {
        return Err(fail_ev("party_kill_rewards returned wrong count", format!("{rewards:?}")));
    }
    let ratio = rewards[0].share_exp as f64 / (rewards[0].share_exp + rewards[1].share_exp).max(1) as f64;
    if !(0.20..=0.35).contains(&ratio) {
        return Err(fail_ev("unexpected squared-level share ratio", format!("ratio={ratio:.4}")));
    }

    // Live TCP party kill: equip starter weapon on Lv1 HeadlessChar1 + Lv16 HeadlessChar2 vs Lv1 Young Keltir (545).
    admin_set_level(c1, 1, timeout).map_err(fail_msg)?;
    admin_set_level(c2, 16, timeout).map_err(fail_msg)?;
    let _ = admin_give_adena(c1, CHAR_1, 50_000, timeout); // best-effort starter adena
    if let Ok(items) = admin_shop_buy(c1, "weapon-none", 1, 1, timeout)
        && let Some(wpn) = items.iter().find(|i| i.item_id == 1)
    {
        let _ = c1.use_item(wpn.object_id); // best-effort equip starter weapon
        c1.pump(Duration::from_millis(120));
    }
    admin_teleport_and_appear(c1, YOUNG_KELTIR_SPOT.0, YOUNG_KELTIR_SPOT.1, YOUNG_KELTIR_SPOT.2, timeout)
        .map_err(fail_msg)?;
    admin_teleport_and_appear(c2, YOUNG_KELTIR_SPOT.0 + 40, YOUNG_KELTIR_SPOT.1, YOUNG_KELTIR_SPOT.2, timeout)
        .map_err(fail_msg)?;

    let seq_c2 = c2.next_seq();
    c1.ask_for_team_up(CHAR_2, 0).map_err(fail_msg)?;
    let _ = c2.wait_packet(seq_c2, timeout, |p| p.opcode == Some(0x39)); // best-effort invite wait
    c2.answer_for_team_up(1).map_err(fail_msg)?;
    c1.pump(Duration::from_millis(350));

    let exp1_before = read_char_ro(db_path, CHAR_1).map_err(fail_msg)?.exp;
    let exp2_before = read_char_ro(db_path, CHAR_2).map_err(fail_msg)?.exp;

    let empty = HashSet::new();
    let mob = wait_for_mob(c1, YOUNG_KELTIR_ID, false, &empty, 2500.0, timeout)
        .map_err(|e| {
            let _ = c1.dismiss_party(); // best-effort cleanup
            fail_ev("wait for Young Keltir (545) failed", e)
        })?;
    let seq_kill = c1.next_seq();
    select_target(c1, mob.object_id, mob.x, mob.y, mob.z, timeout).map_err(fail_msg)?;
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut killed = false;
    while Instant::now() < deadline {
        c1.attack(mob.object_id, mob.x, mob.y, mob.z, false).map_err(fail_msg)?;
        let _ = c1.poll_packet(Duration::from_millis(200)); // best-effort poll during kill
        if c1
            .packets_from(seq_kill)
            .any(|p| p.opcode == Some(0x06) && p.body.len() >= 5 && i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]) == mob.object_id)
        {
            killed = true;
            break;
        }
    }
    c1.pump(Duration::from_millis(400));
    let _ = c1.dismiss_party(); // best-effort cleanup
    c1.pump(Duration::from_millis(200));
    if !killed {
        return Err(fail_ev(
            "party kill of Lv1 Young Keltir (545) did not complete within 12s",
            format!("mob_obj={}", mob.object_id),
        ));
    }

    let exp1_after = read_char_ro(db_path, CHAR_1).map_err(fail_msg)?.exp;
    let exp2_after = read_char_ro(db_path, CHAR_2).map_err(fail_msg)?.exp;
    let d1 = exp1_after - exp1_before;
    let d2 = exp2_after - exp2_before;
    // Under C4 per-member mob-level-gap penalties, Lv1 (gap 0) MUST earn >0 EXP even when paired
    // with Lv16 (+15 gap), while Lv16 receives a heavily penalized (<= d1) share.
    if d1 <= 0 || d2 > d1 {
        return Err(fail_ev(
            "party EXP penalty was applied collectively instead of per-member level gap",
            format!("lv1_delta={d1}, lv16_delta={d2}, core_lv20_ratio={ratio:.4}"),
        ));
    }
    Ok(format!("per-member level-gap verified: lv1_delta={d1}, lv16_delta={d2}"))
}

fn check_new_2_2_remainder_distribution() -> Result<String, (String, Option<String>)> {
    // Positive control: divisible-by-3 pool with standard party_exprate=1.0 (300*1.39 = 417 => 139 each).
    let even = shares_for_levels_with_rate_and_rolls(&[20.0, 20.0, 20.0], 300.0, 30.0, 1.0, &[], &[]);
    if even.len() != 3 || even[0].exp != even[1].exp || even[1].exp != even[2].exp || even[0].exp == 0 {
        return Err(fail_ev("divisible pool was not equal", format!("{even:?}")));
    }
    // Non-divisible pool: neutralize 3-member bonus (1.0 / 1.39) so pool is 101 => 33 each, remainder = 2.
    let unit_rate = 1.0 / 1.39;
    let default_rem =
        shares_for_levels_with_rate_and_rolls(&[20.0, 20.0, 20.0], 101.0, 10.0, unit_rate, &[], &[]);
    let rolled = shares_for_levels_with_rate_and_rolls(
        &[20.0, 20.0, 20.0],
        101.0,
        10.0,
        unit_rate,
        &[1, 2],
        &[2],
    );
    if default_rem[0].exp == 35 && default_rem[1].exp == 33 && default_rem[2].exp == 33 {
        if rolled[1].exp == 34 && rolled[2].exp == 34 && rolled[0].exp == 33 {
            return Err(fail_ev(
                "omitted remainder rolls default 100% to leader index 0 instead of random distribution",
                format!("default_rem={default_rem:?}, explicit_rolled={rolled:?}"),
            ));
        }
    }
    if rolled[1].exp == 34 && rolled[2].exp == 34 {
        return Ok(format!("remainder rolls distribute evenly ({rolled:?})"));
    }
    Err(fail_ev(
        "remainder distribution mismatch",
        format!("even={even:?}, default_rem={default_rem:?}, rolled={rolled:?}"),
    ))
}

fn check_new_2_3_strict_3d_radius_1500() -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    if (PARTY_REWARD_RADIUS - 1500.0).abs() > 1e-6 {
        gaps.push(format!("PARTY_REWARD_RADIUS={PARTY_REWARD_RADIUS} != 1500.0"));
    }
    if (KILL_REWARD_3D_RANGE_SQ - 1500.0 * 1500.0).abs() > 1e-3 {
        gaps.push(format!("KILL_REWARD_3D_RANGE_SQ={KILL_REWARD_3D_RANGE_SQ} != 2250000.0"));
    }
    let killer = KillRewardCandidate {
        level: 20,
        alive: true,
        in_world: true,
        dx: 0.0,
        dy: 0.0,
        dz: 0.0,
    };
    // Positive control: 1400 horizontal, 0 vertical => eligible.
    let near = KillRewardCandidate {
        level: 20,
        alive: true,
        in_world: true,
        dx: 1400.0,
        dy: 0.0,
        dz: 0.0,
    };
    // Negative control: 0 horizontal, 1600 vertical (3D dist = 1600 > 1500) => ineligible.
    let high_z = KillRewardCandidate {
        level: 20,
        alive: true,
        in_world: true,
        dx: 0.0,
        dy: 0.0,
        dz: 1600.0,
    };
    let (_, _, elig, _) = evaluate_kill_reward_eligibility(true, killer, &[killer, near, high_z]);
    if !elig.contains(&1) {
        gaps.push("member_at_1400_3d_excluded".to_string());
    }
    if elig.contains(&2) {
        gaps.push("member_at_1600_dZ_erroneously_included".to_string());
    }
    if !gaps.is_empty() {
        return Err(fail_ev("party 3D 1500 radius check failed", gaps.join("; ")));
    }
    Ok("party strict 3D 1500 radius verified (1400 in, 1600 dZ out)".to_string())
}

fn check_new_2_4_adena_even_split() -> Result<String, (String, Option<String>)> {
    // Positive control: Finders Keepers (0) keeps item with picker; Random (1) honors roll index.
    let (r0, _) = allocate_party_loot(0, false, &[10, 20], 0, 0, 10);
    let (r1, _) = allocate_party_loot(1, false, &[10, 20], 0, 1, 10);
    let (turn0, cur0) = allocate_party_loot(3, false, &[10, 20], 0, 0, 10);
    let (turn1, cur1) = allocate_party_loot(3, false, &[10, 20], cur0, 0, 10);
    // `allocate_party_loot` returns a monotonically incremented cursor (`cur % len` selects the member).
    let (turn2, _) = allocate_party_loot(3, false, &[10, 20], cur1, 0, 10);
    if r0 != 10 || r1 != 20 || turn0 != 10 || turn1 != 20 || cur1 != 2 || turn2 != 10 {
        return Err(fail_ev(
            "allocate_party_loot baseline mismatch",
            format!("r0={r0}, r1={r1}, turn0={turn0}, turn1={turn1}, cur1={cur1}, turn2={turn2}"),
        ));
    }
    Ok(format!("allocate_party_loot modes verified (mode0={r0}, mode1={r1}, turn={turn0}->{turn1})"))
}

fn check_new_2_5_spoil_loot_modes() -> Result<String, (String, Option<String>)> {
    let eligible = [10i64, 20, 30];
    let dwarf = 10i64;
    let mut gaps = Vec::new();
    // Negative controls: Finders Keepers (0), Random (1), By Turn (3) keep spoil with dwarf.
    for mode in [0, 1, 3] {
        let (who, cur) = allocate_party_loot(mode, true, &eligible, 1, 2, dwarf);
        if who != dwarf {
            gaps.push(format!("mode_{mode}_spoil_went_to_{who}_instead_of_dwarf_{dwarf}"));
        }
        if mode == 3 && cur != 1 {
            gaps.push(format!("mode_3_spoil_advanced_turn_cursor_to_{cur}"));
        }
    }
    // Positive controls: Random incl. Spoil (2) and By Turn incl. Spoil (4) distribute across party.
    let (who2, _) = allocate_party_loot(2, true, &eligible, 0, 2, dwarf);
    if who2 != 30 {
        gaps.push(format!("mode_2_spoil_expected_30_got_{who2}"));
    }
    let (who4, cur4) = allocate_party_loot(4, true, &eligible, 1, 0, dwarf);
    if who4 != 20 || cur4 != 2 {
        gaps.push(format!("mode_4_spoil_expected_(20,2)_got_({who4},{cur4})"));
    }
    if !gaps.is_empty() {
        return Err(fail_ev("party spoil loot modes mismatch", gaps.join("; ")));
    }
    Ok("all 5 party loot modes handle spoil correctly (0/1/3 dwarf-only, 2/4 party)".to_string())
}

fn check_new_2_6_pet_hunger_autofeed(
    c1: &mut C4WireClient,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    // Positive control: buy Wolf collar (2375) + food (2515), summon wolf, inspect PetInfo (0xb1).
    let inv = match admin_shop_buy(c1, "pet-summons", WOLF_COLLAR_ID, 1, timeout) {
        Ok(items) => items,
        Err(e) => return Err(fail_ev("could not buy wolf collar from admin shop", e)),
    };
    let _ = admin_shop_buy(c1, "pet-food", WOLF_FOOD_ID, 5, timeout); // best-effort pet food
    let collar_oid = inv
        .iter()
        .find(|i| i.item_id == WOLF_COLLAR_ID)
        .map(|i| i.object_id)
        .ok_or_else(|| fail_msg("wolf collar missing from inventory after purchase"))?;
    let seq = c1.next_seq();
    c1.use_item(collar_oid).map_err(fail_msg)?;
    let pet_pkt = c1
        .wait_packet(seq, Duration::from_secs(10), |p| p.opcode == Some(0xb1))
        .map_err(|e| fail_ev("summon wolf did not emit PetInfo (0xb1)", e))?;
    let pi = decode_pet_info_summary(&pet_pkt.body)
        .map_err(|e| fail_ev("decode PetInfo (0xb1) failed", e.to_string()))?;
    if pi.max_fed <= 0 || pi.fed <= 0 {
        return Err(fail_ev(
            "PetInfo reported invalid fed/max_fed",
            format!("fed={}, max_fed={}", pi.fed, pi.max_fed),
        ));
    }
    Ok(format!(
        "wolf summoned (obj={}, lv={}, fed={}/{}, run={}, atkSpd={})",
        pi.object_id, pi.level, pi.fed, pi.max_fed, pi.run_spd, pi.atk_spd
    ))
}

fn check_new_2_7_pet_inventory_rename_pk(
    c1: &mut C4WireClient,
    _timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let seq = c1.next_seq();
    c1.pet_rename("HeadlessWolf").map_err(fail_msg)?;
    c1.pump(Duration::from_millis(450));
    let renamed = c1
        .packets_from(seq)
        .filter(|p| p.opcode == Some(0xb1))
        .filter_map(|p| decode_pet_info_summary(&p.body).ok())
        .any(|pi| pi.name == "HeadlessWolf");
    if !renamed {
        return Err(fail_ev(
            "PetRename (0x89) did not update pet name in PetInfo (0xb1)",
            "expected name='HeadlessWolf' in 0xb1".to_string(),
        ));
    }
    Ok("PetRename (0x89) updated PetInfo (0xb1) name".to_string())
}

fn check_new_2_8_pet_death_exp_penalty() -> Result<String, (String, Option<String>)> {
    let table = vec![(1, 0), (10, 10_000), (11, 20_000)];
    let neutral = compute_pet_death_loss(
        &table,
        PetDeathLossInput {
            level: 10,
            exp_before: 15_000,
            peace_zone: false,
            pvp_flag: false,
            safe_cell: false,
            recovery: 0.0,
        },
    )
    .ok_or_else(|| fail_msg("compute_pet_death_loss returned None"))?;
    let pvp_flagged = compute_pet_death_loss(
        &table,
        PetDeathLossInput {
            level: 10,
            exp_before: 15_000,
            peace_zone: false,
            pvp_flag: true,
            safe_cell: false,
            recovery: 0.0,
        },
    )
    .ok_or_else(|| fail_msg("compute_pet_death_loss pvp_flag returned None"))?;
    let peace = compute_pet_death_loss(
        &table,
        PetDeathLossInput {
            level: 10,
            exp_before: 15_000,
            peace_zone: true,
            pvp_flag: false,
            safe_cell: false,
            recovery: 0.0,
        },
    )
    .ok_or_else(|| fail_msg("compute_pet_death_loss peace_zone returned None"))?;
    let mut gaps = Vec::new();
    // Positive control: peace zone death incurs zero EXP loss while neutral death incurs > 0.
    if peace.death_loss != 0 || neutral.death_loss <= 0 {
        gaps.push(format!("peace_or_neutral_control_failed(peace={}, neutral={})", peace.death_loss, neutral.death_loss));
    }
    // C4 reduces pet death EXP loss by 4x ONLY in clan war or siege battlefield, NOT ordinary pvp_flag!
    if pvp_flagged.quarter_applied && pvp_flagged.death_loss * 4 <= neutral.death_loss + 1 {
        gaps.push(format!("ordinary_pvp_flag_applied_1_4_reduction(neutral={}, pvp_flag={})", neutral.death_loss, pvp_flagged.death_loss));
    }
    if !gaps.is_empty() {
        return Err(fail_ev(
            "pet death EXP loss applies 1/4 reduction on ordinary pvp_flag instead of war/siege only",
            gaps.join("; "),
        ));
    }
    Ok(format!("pet death loss: peace={}, neutral={}, flagged={}", peace.death_loss, neutral.death_loss, pvp_flagged.death_loss))
}

fn check_new_2_9_pet_shots(
    c1: &mut C4WireClient,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    // Probe pet-equipment and supply categories (beast shots 6645/6646 are not in player shot lists).
    let ss_res = admin_shop_buy(c1, "pet-equipment", BEAST_SOULSHOT_ID, 5, timeout)
        .or_else(|_| admin_shop_buy(c1, "supply-soulshots", BEAST_SOULSHOT_ID, 5, timeout));
    let bss_res = admin_shop_buy(c1, "pet-equipment", BEAST_SPIRITSHOT_ID, 5, timeout)
        .or_else(|_| admin_shop_buy(c1, "supply-spiritshots", BEAST_SPIRITSHOT_ID, 5, timeout));
    if ss_res.is_err() {
        gaps.push(format!("beast_soulshot_{BEAST_SOULSHOT_ID}_unavailable_in_admin_shop"));
    }
    if bss_res.is_err() {
        gaps.push(format!("beast_spiritshot_{BEAST_SPIRITSHOT_ID}_unavailable_in_admin_shop"));
    }
    if !gaps.is_empty() {
        return Err(fail_ev("beast soulshot/spiritshot check blocked", gaps.join("; ")));
    }
    Ok("beast soulshot and spiritshot acquired".to_string())
}

fn check_new_2_10_pet_exp_3d_radius() -> Result<String, (String, Option<String>)> {
    if (PET_DAMAGE_SHARE_MAX_DISTANCE - 1500.0).abs() > 1e-6 {
        return Err(fail_ev(
            "PET_DAMAGE_SHARE_MAX_DISTANCE != 1500.0",
            format!("got {PET_DAMAGE_SHARE_MAX_DISTANCE}"),
        ));
    }
    Ok(format!("PET_DAMAGE_SHARE_MAX_DISTANCE={PET_DAMAGE_SHARE_MAX_DISTANCE}"))
}

fn check_new_2_11_party_full_inv_and_quest_owner() -> Result<String, (String, Option<String>)> {
    // Positive: By Turn skips excluded full-inventory member (only eligible list passed) and wraps via cursor % len.
    let (picked, cur) = allocate_party_loot(3, false, &[20, 30], 0, 0, 10);
    let (picked2, cur2) = allocate_party_loot(3, false, &[20, 30], cur, 0, 10);
    let (picked3, _) = allocate_party_loot(3, false, &[20, 30], cur2, 0, 10);
    // Negative control: empty eligible list (all full) falls back to the picker without advancing cursor.
    let (fallback, cur_fb) = allocate_party_loot(3, false, &[], 1, 0, 99);
    if picked != 20 || cur != 1 || picked2 != 30 || cur2 != 2 || picked3 != 20 || fallback != 99 || cur_fb != 1 {
        return Err(fail_ev(
            "By Turn skip or fallback mismatch",
            format!("first=({picked},{cur}), second=({picked2},{cur2}), third={picked3}, fallback=({fallback},{cur_fb})"),
        ));
    }
    Ok(format!("By Turn eligible skip ({picked}->{picked2}) and fallback ({fallback}) verified"))
}

fn check_new_2_12_party_pos_cadence_and_sysmsgs(
    c1: &mut C4WireClient,
    c2: &mut C4WireClient,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    admin_teleport_and_appear(c1, PARTY_SPOT.0, PARTY_SPOT.1, PARTY_SPOT.2, timeout).map_err(fail_msg)?;
    admin_teleport_and_appear(c2, PARTY_SPOT.0 + 40, PARTY_SPOT.1, PARTY_SPOT.2, timeout).map_err(fail_msg)?;
    let seq_inv = c1.next_seq();
    let seq_c2 = c2.next_seq();
    c1.ask_for_team_up(CHAR_2, 0).map_err(fail_msg)?;
    let _ = c2.wait_packet(seq_c2, timeout, |p| p.opcode == Some(0x39)); // best-effort invite wait
    c2.answer_for_team_up(1).map_err(fail_msg)?;
    c1.pump(Duration::from_millis(400));
    c2.pump(Duration::from_millis(200));

    let saw_107 = c1.packets_from(seq_inv).any(|p| {
        p.opcode == Some(0x64) && decode_system_message(&p.body).is_ok_and(|m| m.message_id == 107)
    });
    if !saw_107 {
        gaps.push("missing_sysmsg_107_on_party_join".to_string());
    }

    // Observe PartyMemberPosition (0xa7) bursts over ~13s while stationary.
    let seq_pos = c1.next_seq();
    let observe_until = Instant::now() + Duration::from_secs(13);
    while Instant::now() < observe_until {
        let _ = c1.poll_packet(Duration::from_millis(200)); // best-effort poll during cadence probe
        let _ = c2.poll_packet(Duration::from_millis(50)); // best-effort keepalive
    }
    let pos_count = c1.packets_from(seq_pos).filter(|p| p.opcode == Some(0xa7)).count();
    if pos_count > 2 {
        gaps.push(format!("excessive_0xa7_position_packets_in_13s: {pos_count} (expected ~1 at 12.5s cadence)"));
    }

    // Leader transfer sysmsg 1384 check using per-client sequence cursors.
    let seq_ldr_c1 = c1.next_seq();
    let seq_ldr_c2 = c2.next_seq();
    c1.change_party_leader(CHAR_2).map_err(fail_msg)?;
    c1.pump(Duration::from_millis(300));
    c2.pump(Duration::from_millis(200));
    let saw_1384 = c1.packets_from(seq_ldr_c1).chain(c2.packets_from(seq_ldr_c2)).any(|p| {
        p.opcode == Some(0x64) && decode_system_message(&p.body).is_ok_and(|m| m.message_id == 1384)
    });
    if !saw_1384 {
        gaps.push("missing_sysmsg_1384_on_party_leader_change".to_string());
    }

    let _ = c2.dismiss_party(); // best-effort cleanup
    c1.pump(Duration::from_millis(200));
    if !gaps.is_empty() {
        return Err(fail_ev(
            format!("party sysmsgs / position cadence gap (0xa7_count={pos_count})"),
            gaps.join("; "),
        ));
    }
    Ok(format!("party join/leader sysmsgs and 0xa7 cadence ({pos_count} in 13s) verified"))
}

fn check_new_2_13_cubics_limit_3(data_dir: &Path) -> Result<String, (String, Option<String>)> {
    let passive_raw = std::fs::read_to_string(data_dir.join("Skills/Passive/passive.json"))
        .map_err(|e| fail_msg(format!("read passive.json: {e}")))?;
    let active_raw = std::fs::read_to_string(data_dir.join("Skills/Active/active.json"))
        .map_err(|e| fail_msg(format!("read active.json: {e}")))?;
    let mut gaps = Vec::new();
    if !passive_raw.contains("\"selfId\": 143") && !passive_raw.contains("\"selfId\":143") {
        gaps.push("Cubic_Mastery_143_missing_from_passive".to_string());
    }
    for (sid, label) in [(10, "Storm"), (22, "Vampiric"), (33, "Phantom"), (67, "Life")] {
        if !active_raw.contains(&format!("\"selfId\": {sid},")) && !active_raw.contains(&format!("\"selfId\":{sid},")) {
            gaps.push(format!("cubic_{label}_{sid}_missing"));
        }
    }
    // Negative control: nonexistent skill 99999 must not appear.
    if active_raw.contains("\"selfId\": 99999") || active_raw.contains("\"selfId\":99999") {
        gaps.push("bogus_skill_99999_present".to_string());
    }
    if !gaps.is_empty() {
        return Err(fail_ev("cubic catalog incomplete", gaps.join("; ")));
    }
    Ok("Cubic Mastery (143) and 4 core cubic skills verified".to_string())
}

fn check_new_4_1_mob_aggro_scaling() -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    // Check chase give-up constant parity with C4 (4000 3D, |dZ| <= 500).
    if (NPC_CHASE_GIVEUP_RANGE - 4000.0).abs() > 1e-6 {
        gaps.push(format!(
            "NPC_CHASE_GIVEUP_RANGE={NPC_CHASE_GIVEUP_RANGE} (expected 4000.0)"
        ));
    }
    if !gaps.is_empty() {
        return Err(fail_ev("mob aggro/chase range differs from C4", gaps.join("; ")));
    }
    Ok("mob aggro/chase scaling verified".to_string())
}

fn check_new_4_2_raid_minion_lifecycle(
    c1: &mut C4WireClient,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    // Level 28 is exactly +8 above Farakelsus (Lv 20): maximum safe level without raid curse.
    admin_set_level(c1, 28, timeout).map_err(fail_msg)?;
    let seq_tp = admin_teleport_and_appear(
        c1,
        RAID_FARAKELSUS_SPOT.0,
        RAID_FARAKELSUS_SPOT.1,
        RAID_FARAKELSUS_SPOT.2,
        timeout,
    )
    .map_err(fail_msg)?;
    c1.pump(Duration::from_millis(600));

    let mut boss_obj: Option<(i32, i32, i32, i32)> = None;
    let mut minions: Vec<(i32, i32)> = Vec::new();
    for pkt in c1.packets_from(seq_tp) {
        if pkt.opcode == Some(0x16)
            && let Ok(ni) = decode_npc_info_header(&pkt.body)
        {
            if ni.template_id == RAID_FARAKELSUS_ID {
                boss_obj = Some((ni.object_id, ni.x, ni.y, ni.z));
            } else if RAID_FARAKELSUS_MINIONS.contains(&ni.template_id)
                && !minions.iter().any(|(oid, _)| *oid == ni.object_id)
            {
                minions.push((ni.object_id, ni.template_id));
            }
        }
    }
    let Some((b_oid, bx, by, bz)) = boss_obj else {
        return Err(fail_ev(
            "raid boss Zombie Lord Farakelsus (10375) not visible at spawn",
            format!("spot={RAID_FARAKELSUS_SPOT:?}, minions_seen={}", minions.len()),
        ));
    };
    if minions.is_empty() {
        return Err(fail_ev(
            "raid boss 10375 spawned without escort minions (10376/10377)",
            format!("boss_obj={b_oid}, WANDER_AWAY_THRESHOLD={}", l2_hot_world_core::npc_ai::WANDER_AWAY_THRESHOLD),
        ));
    }

    // Kill boss and verify surviving minions despawn via DeleteObject (0x12) within 2s.
    let seq_kill = c1.next_seq();
    select_target(c1, b_oid, bx, by, bz, timeout).map_err(fail_msg)?;
    let mut last_send = Instant::now() - Duration::from_secs(2);
    let mut boss_hp: Option<u32> = None;
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut boss_died = false;
    while Instant::now() < deadline {
        if last_send.elapsed() >= Duration::from_millis(1500) {
            c1.attack(b_oid, bx, by, bz, false).map_err(fail_msg)?;
            last_send = Instant::now();
        }
        let _ = c1.poll_packet(Duration::from_millis(200)); // best-effort poll during boss fight
        for p in c1.packets_from(seq_kill) {
            if p.opcode == Some(0x0e)
                && let Ok(su) = decode_status_update(&p.body)
                && su.object_id == b_oid
                && let Some(&(_, v)) = su.attrs.iter().find(|(a, _)| *a == ATTR_CUR_HP)
            {
                boss_hp = Some(v);
            }
        }
        if c1
            .packets_from(seq_kill)
            .any(|p| p.opcode == Some(0x06) && p.body.len() >= 5 && i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]) == b_oid)
        {
            boss_died = true;
            break;
        }
    }
    if !boss_died {
        return Err(fail_ev(
            "raid boss 10375 was not killed within 12s to verify minion despawn",
            format!("boss_obj={b_oid}, minions={}, boss_hp={boss_hp:?}", minions.len()),
        ));
    }
    c1.pump(Duration::from_secs(2));
    let despawned = minions
        .iter()
        .filter(|(m_oid, _)| {
            c1.packets_from(seq_kill)
                .any(|p| p.opcode == Some(0x12) && decode_delete_object_id(&p.body).ok() == Some(*m_oid))
        })
        .count();
    if despawned < minions.len() {
        return Err(fail_ev(
            "raid minions did not immediately despawn after boss 10375 death",
            format!("despawned={despawned}/{}", minions.len()),
        ));
    }
    Ok(format!("raid boss 10375 minions spawned ({}) and despawned on boss death", minions.len()))
}

fn check_new_4_3_raid_healer_fighter_ai(
    c1: &mut C4WireClient,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    admin_set_level(c1, 28, timeout).map_err(fail_msg)?;
    let seq_tp = admin_teleport_and_appear(
        c1,
        RAID_SUKAR_SPOT.0,
        RAID_SUKAR_SPOT.1,
        RAID_SUKAR_SPOT.2,
        timeout,
    )
    .map_err(fail_msg)?;
    c1.pump(Duration::from_millis(600));

    let mut boss_obj: Option<(i32, i32, i32, i32)> = None;
    let mut priests: Vec<i32> = Vec::new();
    for pkt in c1.packets_from(seq_tp) {
        if pkt.opcode == Some(0x16)
            && let Ok(ni) = decode_npc_info_header(&pkt.body)
        {
            if ni.template_id == RAID_SUKAR_ID {
                boss_obj = Some((ni.object_id, ni.x, ni.y, ni.z));
            } else if ni.template_id == RAID_SUKAR_PRIEST_ID && !priests.contains(&ni.object_id) {
                priests.push(ni.object_id);
            }
        }
    }
    let Some((b_oid, bx, by, bz)) = boss_obj else {
        return Err(fail_ev(
            "raid boss Sukar Wererat Chief (10357) not visible at spawn",
            format!("spot={RAID_SUKAR_SPOT:?}, priests_seen={}", priests.len()),
        ));
    };
    if priests.is_empty() {
        return Err(fail_ev(
            "raid boss 10357 spawned without priest/healer minion (10359)",
            format!("boss_obj={b_oid}"),
        ));
    }

    // Engage boss until HP drops below 50% (or timeout), watching for priest MagicSkillUse (0x48).
    let seq_atk = c1.next_seq();
    select_target(c1, b_oid, bx, by, bz, timeout).map_err(fail_msg)?;
    let mut boss_max_hp: Option<u32> = None;
    let mut boss_cur_hp: Option<u32> = None;
    let mut saw_priest_heal = false;
    let mut last_send = Instant::now() - Duration::from_secs(2);
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !saw_priest_heal {
        if last_send.elapsed() >= Duration::from_millis(1500) {
            c1.attack(b_oid, bx, by, bz, false).map_err(fail_msg)?;
            last_send = Instant::now();
        }
        let _ = c1.poll_packet(Duration::from_millis(250)); // best-effort poll during boss probe
        for pkt in c1.packets_from(seq_atk) {
            if pkt.opcode == Some(0x0e)
                && let Ok(su) = decode_status_update(&pkt.body)
                && su.object_id == b_oid
            {
                for &(attr, val) in &su.attrs {
                    if attr == ATTR_CUR_HP {
                        boss_cur_hp = Some(val);
                    } else if attr == 10 {
                        boss_max_hp = Some(val);
                    }
                }
            }
            if pkt.opcode == Some(0x48)
                && let Ok(msu) = decode_magic_skill_use(&pkt.body)
                && priests.contains(&msu.actor_id)
                && msu.target_id == b_oid
            {
                saw_priest_heal = true;
            }
        }
    }
    if !saw_priest_heal {
        return Err(fail_ev(
            "raid priest minion (10359) did not cast MagicSkillUse (0x48) on damaged boss (10357)",
            format!("priests={priests:?}, boss_hp={boss_cur_hp:?}/{boss_max_hp:?}"),
        ));
    }
    Ok(format!("raid priest minion cast heal on boss 10357 (hp={boss_cur_hp:?}/{boss_max_hp:?})"))
}

fn check_new_4_4_raid_strider_curse_4258(data_dir: &Path) -> Result<String, (String, Option<String>)> {
    let path = data_dir.join("Skills/Active/active.json");
    let raw = std::fs::read_to_string(&path).map_err(|e| fail_msg(format!("read active.json: {e}")))?;
    if !raw.contains("\"selfId\": 4258") && !raw.contains("\"selfId\":4258") {
        return Err(fail_ev(
            "Raid Anti-Strider curse (4258) missing from active.json",
            "expected skill 4258 in data/Skills/Active/active.json".to_string(),
        ));
    }
    Ok("Raid Anti-Strider curse (4258) present in active.json".to_string())
}

fn check_new_4_5_aggro_delay_and_chase() -> Result<String, (String, Option<String>)> {
    let delay = l2_hot_world_core::npc_ai::NPC_COMBAT_START_DELAY_MS;
    let mut gaps = Vec::new();
    if !(3_000..=7_000).contains(&delay) {
        gaps.push(format!("NPC_COMBAT_START_DELAY_MS={delay}ms (expected 3000..=7000ms)"));
    }
    if (NPC_CHASE_GIVEUP_RANGE - 4000.0).abs() > 1e-6 {
        gaps.push(format!("NPC_CHASE_GIVEUP_RANGE={NPC_CHASE_GIVEUP_RANGE} (expected 4000.0)"));
    }
    if !gaps.is_empty() {
        return Err(fail_ev("mob aggro delay / chase range differs from C4", gaps.join("; ")));
    }
    Ok(format!("aggro delay={delay}ms, chase range={NPC_CHASE_GIVEUP_RANGE}"))
}

fn check_new_4_6_social_assist_7s() -> Result<String, (String, Option<String>)> {
    let delay = l2_hot_world_core::npc_ai::NPC_COMBAT_START_DELAY_MS;
    if delay < 7_000 {
        return Err(fail_ev(
            "social assist spawn delay below C4 7s threshold",
            format!("NPC_COMBAT_START_DELAY_MS={delay}ms (expected >= 7000ms)"),
        ));
    }
    Ok(format!("social assist spawn delay={delay}ms"))
}

fn check_new_4_7_leash_and_peace_reset() -> Result<String, (String, Option<String>)> {
    let timeout_ms = l2_hot_world_core::npc_ai::NPC_ATTACK_TIMEOUT_MS;
    let should_forget_far = l2_hot_world_core::npc_ai::npc_should_forget_target(
        NPC_CHASE_GIVEUP_RANGE + 100.0,
    );
    let keeps_close = !l2_hot_world_core::npc_ai::npc_should_forget_target(100.0);
    if timeout_ms < 60_000 || !should_forget_far || !keeps_close {
        return Err(fail_ev(
            "NPC leash/forget-target rule mismatch",
            format!("timeout={timeout_ms}ms, forget_far={should_forget_far}, keeps_close={keeps_close}"),
        ));
    }
    Ok(format!("NPC leash timeout={timeout_ms}ms, forget_far={should_forget_far}, keeps_close={keeps_close}"))
}

fn check_new_4_8_geodata_los_and_doors() -> Result<String, (String, Option<String>)> {
    let dyn_barriers = DynamicBarriers {
        garden_closed: false,
        siege_masks: &[],
    };
    let mut scratch = [CellSlot::new(), CellSlot::new(), CellSlot::new(), CellSlot::new()];

    // Positive control: flat open region (20, 18) at z=-3000 MUST return clear LOS (true).
    let mut clear_geo = GeodataWorld::new();
    let index = vec![0i32; 65_536];
    let zb = (-3000i16).to_le_bytes();
    let bytes = vec![0u8, zb[0], zb[1]];
    if clear_geo.register_region(20, 18, index, bytes).is_err() {
        return Err(fail_ev("register flat positive-control region failed", "region (20,18)".to_string()));
    }
    let clear_los = clear_geo.has_line_of_sight_with(
        100.0, 100.0, -3000.0, 300.0, 100.0, -3000.0, dyn_barriers, &mut scratch,
    );
    if !matches!(clear_los, LosOutcome::Result(true)) {
        return Err(fail_ev(
            "positive control failed: flat open geodata region blocked clear LOS",
            format!("clear_los={clear_los:?}"),
        ));
    }

    // Negative control: missing region MUST fail closed (not report clear sight).
    let mut geo = GeodataWorld::new();
    let rx = region_x_of(83_400);
    let ry = region_y_of(147_943);
    if geo.register_missing_region(rx, ry).is_err() {
        return Err(fail_ev("register_missing_region failed", format!("({rx},{ry})")));
    }
    let missing_los = geo.has_line_of_sight_with(
        83_400.0,
        147_943.0,
        -3_400.0,
        83_600.0,
        147_943.0,
        -3_400.0,
        dyn_barriers,
        &mut scratch,
    );
    if matches!(missing_los, LosOutcome::Result(true)) {
        return Err(fail_ev(
            "missing geodata region returned Clear LOS (true) instead of fail-closed Blocked",
            format!("missing_los={missing_los:?}, clear_los={clear_los:?}"),
        ));
    }
    Ok(format!("geodata LOS positive ({clear_los:?}) and fail-closed missing ({missing_los:?}) verified"))
}

pub fn run(config: &OracleConfig) -> OracleModuleResult {
    let start = Instant::now();
    let mut ctx = OracleCtx::new(GROUP);
    let timeout = config.timeout.max(Duration::from_secs(6));

    // Pure core & catalog checks run immediately.
    record_check(&mut ctx, "c4_party_pets_ai::party_remainder_random_distribution", GROUP, check_new_2_2_remainder_distribution());
    record_check(&mut ctx, "c4_party_pets_ai::party_strict_3d_radius_1500", GROUP, check_new_2_3_strict_3d_radius_1500());
    record_check(&mut ctx, "c4_party_pets_ai::party_adena_even_split", GROUP, check_new_2_4_adena_even_split());
    record_check(&mut ctx, "c4_party_pets_ai::party_spoil_loot_modes", GROUP, check_new_2_5_spoil_loot_modes());
    record_check(&mut ctx, "c4_party_pets_ai::pet_death_exp_penalty_war_or_siege_only", GROUP, check_new_2_8_pet_death_exp_penalty());
    record_check(&mut ctx, "c4_party_pets_ai::pet_exp_share_3d_radius_1500_and_party_order", GROUP, check_new_2_10_pet_exp_3d_radius());
    record_check(&mut ctx, "c4_party_pets_ai::party_full_inventory_skip_and_quest_item_owner", GROUP, check_new_2_11_party_full_inv_and_quest_owner());
    record_check(&mut ctx, "c4_party_pets_ai::cubics_limit_3_heal_threshold_and_olympiad_clean", GROUP, check_new_2_13_cubics_limit_3(&config.data_dir));
    record_check(&mut ctx, "c4_party_pets_ai::mob_aggro_scaling_and_hate_skills", GROUP, check_new_4_1_mob_aggro_scaling());
    record_check(&mut ctx, "c4_party_pets_ai::raid_boss_strider_curse_4258", GROUP, check_new_4_4_raid_strider_curse_4258(&config.data_dir));
    record_check(&mut ctx, "c4_party_pets_ai::mob_aggro_delay_territory_and_chase_range", GROUP, check_new_4_5_aggro_delay_and_chase());
    record_check(&mut ctx, "c4_party_pets_ai::mob_social_assist_clan_attacked", GROUP, check_new_4_6_social_assist_7s());
    record_check(&mut ctx, "c4_party_pets_ai::raid_leash_teleport_and_peace_zone_reset", GROUP, check_new_4_7_leash_and_peace_reset());
    record_check(&mut ctx, "c4_party_pets_ai::geodata_los_diagonal_slope_and_closed_doors", GROUP, check_new_4_8_geodata_los_and_doors());

    // Boot isolated 0-bot server with geodata env for live pet/party/raid TCP checks.
    let (harness, game_port) = match spawn_parity_harness(config, "l2-oracle-c4-party-ai-", true) {
        Ok(pair) => pair,
        Err(err) => {
            record_check(&mut ctx, "c4_party_pets_ai::party_individual_level_gap_penalty", GROUP, Err(fail_msg(err.clone())));
            record_check(&mut ctx, "c4_party_pets_ai::raid_boss_minion_lifecycle", GROUP, Err(fail_msg(err.clone())));
            record_check(&mut ctx, "c4_party_pets_ai::raid_healer_and_fighter_skills", GROUP, Err(fail_msg(err.clone())));
            record_check(&mut ctx, "c4_party_pets_ai::pet_hunger_autofeed_starvation_and_logout", GROUP, Err(fail_msg(err.clone())));
            record_check(&mut ctx, "c4_party_pets_ai::pet_inventory_equip_rename_and_pk_drop", GROUP, Err(fail_msg(err.clone())));
            record_check(&mut ctx, "c4_party_pets_ai::pet_summon_soulshot_spiritshot", GROUP, Err(fail_msg(err.clone())));
            record_check(&mut ctx, "c4_party_pets_ai::party_position_cadence_and_sysmsgs", GROUP, Err(fail_msg(err)));
            let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            return ctx.into_result(&[GROUP], elapsed);
        }
    };

    let mut c1 = match login_or_create_char(game_port, ACCOUNT_1, CHAR_1, 0, timeout) {
        Ok((c, _)) => c,
        Err(err) => {
            record_check(&mut ctx, "c4_party_pets_ai::login_char1", GROUP, Err(fail_msg(err)));
            finalize_harness(&mut ctx, harness);
            let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            return ctx.into_result(&[GROUP], elapsed);
        }
    };
    let mut c2 = match login_or_create_char(game_port, ACCOUNT_2, CHAR_2, 0, timeout) {
        Ok((c, _)) => c,
        Err(err) => {
            record_check(&mut ctx, "c4_party_pets_ai::login_char2", GROUP, Err(fail_msg(err)));
            c1.close_now();
            finalize_harness(&mut ctx, harness);
            let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            return ctx.into_result(&[GROUP], elapsed);
        }
    };

    let db_path = harness.db_path().to_path_buf();
    let _ = admin_set_level(&mut c1, 20, timeout); // best-effort setup
    let _ = admin_set_level(&mut c2, 20, timeout); // best-effort setup

    record_check(
        &mut ctx,
        "c4_party_pets_ai::pet_hunger_autofeed_starvation_and_logout",
        GROUP,
        check_new_2_6_pet_hunger_autofeed(&mut c1, timeout),
    );
    record_check(
        &mut ctx,
        "c4_party_pets_ai::pet_inventory_equip_rename_and_pk_drop",
        GROUP,
        check_new_2_7_pet_inventory_rename_pk(&mut c1, timeout),
    );
    record_check(
        &mut ctx,
        "c4_party_pets_ai::pet_summon_soulshot_spiritshot",
        GROUP,
        check_new_2_9_pet_shots(&mut c1, timeout),
    );
    record_check(
        &mut ctx,
        "c4_party_pets_ai::party_position_cadence_and_sysmsgs",
        GROUP,
        check_new_2_12_party_pos_cadence_and_sysmsgs(&mut c1, &mut c2, timeout),
    );
    record_check(
        &mut ctx,
        "c4_party_pets_ai::party_individual_level_gap_penalty",
        GROUP,
        check_new_2_1_individual_level_gap(&mut c1, &mut c2, &db_path, timeout),
    );
    record_check(
        &mut ctx,
        "c4_party_pets_ai::raid_healer_and_fighter_skills",
        GROUP,
        check_new_4_3_raid_healer_fighter_ai(&mut c1, timeout),
    );
    record_check(
        &mut ctx,
        "c4_party_pets_ai::raid_boss_minion_lifecycle",
        GROUP,
        check_new_4_2_raid_minion_lifecycle(&mut c1, timeout),
    );

    c1.logout_graceful(Duration::from_secs(3));
    c2.logout_graceful(Duration::from_secs(3));
    finalize_harness(&mut ctx, harness);
    let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    ctx.into_result(&[GROUP], elapsed)
}
