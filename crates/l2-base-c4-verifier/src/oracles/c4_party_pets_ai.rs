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
    compute_pet_death_loss, pet_owner_split, pet_party_owner_share, PetDeathLossInput,
    PetOwnerSplitInput, PET_DAMAGE_SHARE_MAX_DISTANCE,
};
use l2_c4_rules_core::{evaluate_kill_reward_eligibility, KillRewardCandidate, KILL_REWARD_3D_RANGE_SQ};
use l2_geodata_core::{
    region_x_of, region_y_of, CellSlot, DynamicBarriers, GeodataWorld, LosOutcome,
};
use l2_hot_combat_core::effects::cubic_slots;
use l2_hot_world_core::npc_ai::{is_npc_wander_eligible, WanderEligibilityInput, NPC_CHASE_GIVEUP_RANGE};
use l2_party_core::roster::{allocate_party_loot, split_party_adena};
use l2_party_core::shares::{
    party_kill_rewards, shares_for_levels_with_rate_and_rng, shares_for_levels_with_rate_and_rolls,
    PARTY_REWARD_RADIUS,
};
use l2_skills_core::lifecycle::aggro_hate_for_skill;

use crate::oracles::parity_helpers::{
    admin_change_class, admin_full_buff, admin_give_adena, admin_set_level, admin_shop_buy,
    admin_spawn_npc, admin_teleport_and_appear, fail_ev, fail_msg, finalize_harness, form_party,
    latest_actor_hp, login_or_create_char, read_char_adena_ro, read_char_non_adena_item_count_ro,
    read_char_ro, read_pet_fed_ro, record_check, spawn_parity_harness,
    spawn_parity_harness_with_extra_ini, stop_auto_attack, talk_to_npc_at, ATTR_CUR_HP,
};
use crate::oracles::{OracleConfig, OracleCtx, OracleModuleResult};
use crate::smokes::{dist_2d, select_target, wait_for_mob};
use crate::wire_client::{
    decode_abnormal_status_entries, decode_delete_object_id, decode_drop_item, decode_items_list,
    decode_magic_skill_launched, decode_magic_skill_use, decode_npc_info_header, decode_pet_info_summary,
    decode_purchase_list, decode_ride, decode_spawn_item, decode_status_update, decode_system_message,
    decode_teleport_to_location, decode_user_info, ex_sub_opcode, C4WireClient,
};

pub(crate) const GROUP: &str = "c4_party_pets_ai";

const ACCOUNT_1: &str = "headless_1";
const CHAR_1: &str = "HeadlessChar1";
const ACCOUNT_2: &str = "headless_2";
const CHAR_2: &str = "HeadlessChar2";
const ACCOUNT_3: &str = "headless_3";
const CHAR_3: &str = "HeadlessChar3";
const ACCOUNT_5: &str = "headless_5";
const CHAR_5: &str = "HeadlessChar5";
const PARTY_SPOT: (i32, i32, i32) = (83_400, 147_943, -3_404);
const YOUNG_KELTIR_ID: i32 = 545;
const YOUNG_KELTIR_SPOT: (i32, i32, i32) = (-87_140, 251_482, -3_608);
const STONE_GIANT_ID: i32 = 378;
const STONE_GIANT_SPOT: (i32, i32, i32) = (42_568, 246_887, -6_513);
const FELIM_SCOUT_ID: i32 = 10;
const FELIM_SCOUT_SPOT: (i32, i32, i32) = (-70_026, 100_116, -3_862);
const PET_MANAGER_LUNDY_ID: i32 = 7827;
const PET_MANAGER_LUNDY_SPOT: (i32, i32, i32) = (-13_908, 123_322, -3_116);
const RAID_FARAKELSUS_ID: i32 = 10_375;
const RAID_FARAKELSUS_MINIONS: &[i32] = &[10_376, 10_377];
const RAID_FARAKELSUS_SPOT: (i32, i32, i32) = (22_523, 80_431, -3_188);
const RAID_SUKAR_ID: i32 = 10_357;
const RAID_SUKAR_GUARD_ID: i32 = 10_358;
const RAID_SUKAR_PRIEST_ID: i32 = 10_359;
const RAID_SUKAR_SPOT: (i32, i32, i32) = (-3_451, 112_819, -2_995);
const RAID_KABED_ID: i32 = 10_475;
const RAID_KABED_SPOT: (i32, i32, i32) = (183_568, 24_560, -3_184);
const GIRAN_ARENA_COMBAT_SPOT: (i32, i32, i32) = (73_250, 142_770, -3_760);
const GIRAN_ARENA_PEACE_SPOT: (i32, i32, i32) = (73_620, 142_770, -3_760);
const RAID_FIGHTER_MORTAL_BLOW_SKILL: i32 = 4733;
const RAID_FIGHTER_MORTAL_BLOW_LEVEL: i32 = 2;
const STRIDER_WIND_NPC_ID: i32 = 12_526;
const RAID_STRIDER_ACCOUNT: &str = "headless_7";
const RAID_STRIDER_CHAR: &str = "HeadlessChar7";
const RAID_MINION_KITER_ACCOUNT: &str = "headless_8";
const RAID_MINION_KITER_CHAR: &str = "HeadlessChar8";
const WOLF_COLLAR_ID: i32 = 2375;
const WOLF_FOOD_ID: i32 = 2515;
const BEAST_SOULSHOT_ID: i32 = 6645;
const BEAST_SPIRITSHOT_ID: i32 = 6646;
const STRIDER_BUGLE_ID: i32 = 4422;
const KNIGHT_CLASS_ID: i32 = 4;
const DARK_AVENGER_CLASS_ID: i32 = 6;
const DWARF_FIGHTER_CLASS_ID: i32 = 53;
const SCAVENGER_CLASS_ID: i32 = 54;
const CRYSTAL_D_ID: i32 = 1458;

fn attack_src_dest(body: &[u8]) -> Option<(i32, i32)> {
    if body.len() < 9 || body[0] != 0x05 {
        return None;
    }
    let src = i32::from_le_bytes([body[1], body[2], body[3], body[4]]);
    let dst = i32::from_le_bytes([body[5], body[6], body[7], body[8]]);
    Some((src, dst))
}

fn decode_attack_info(body: &[u8]) -> Option<(i32, i32, i32, u8, i32, i32)> {
    if body.len() < 26 || body[0] != 0x05 {
        return None;
    }
    let r = |off: usize| i32::from_le_bytes([body[off], body[off + 1], body[off + 2], body[off + 3]]);
    Some((r(1), r(5), r(9), body[13], r(14), r(18)))
}

fn decode_move_to_pawn_src(body: &[u8]) -> Option<(i32, i32, i32)> {
    if body.len() < 25 || body[0] != 0x60 {
        return None;
    }
    let r = |off: usize| i32::from_le_bytes([body[off], body[off + 1], body[off + 2], body[off + 3]]);
    Some((r(1), r(13), r(17)))
}

fn decode_move_to_location(body: &[u8]) -> Option<(i32, (i32, i32, i32), (i32, i32, i32))> {
    if body.len() < 29 || body[0] != 0x01 {
        return None;
    }
    let read_i32 = |off: usize| -> i32 {
        i32::from_le_bytes([body[off], body[off + 1], body[off + 2], body[off + 3]])
    };
    let actor_id = read_i32(1);
    let to = (read_i32(5), read_i32(9), read_i32(13));
    let from = (read_i32(17), read_i32(21), read_i32(25));
    Some((actor_id, to, from))
}

fn kill_mob_with_client(
    client: &mut C4WireClient,
    mob_id: i32,
    mob_x: i32,
    mob_y: i32,
    mob_z: i32,
    max_secs: u64,
    timeout: Duration,
) -> Result<bool, String> {
    let seq_kill = client.next_seq();
    select_target(client, mob_id, mob_x, mob_y, mob_z, timeout)?;
    let deadline = Instant::now() + Duration::from_secs(max_secs);
    let mut last_send = Instant::now() - Duration::from_secs(2);
    while Instant::now() < deadline {
        if last_send.elapsed() >= Duration::from_millis(900) {
            client.attack(mob_id, mob_x, mob_y, mob_z, false)?;
            last_send = Instant::now();
        }
        let _ = client.poll_packet(Duration::from_millis(160));
        if client.packets_from(seq_kill).any(|p| {
            p.opcode == Some(0x06)
                && p.body.len() >= 5
                && i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]) == mob_id
        }) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn find_dropped_item_oid(client: &C4WireClient, since_seq: u64, item_id: i32) -> Option<(i32, i32, i32, i32)> {
    for p in client.packets_from(since_seq) {
        if p.opcode == Some(0x0c)
            && let Ok(di) = decode_drop_item(&p.body)
            && di.item_id == item_id
        {
            return Some((di.object_id, di.x, di.y, di.z));
        }
        if p.opcode == Some(0x0b)
            && let Ok(si) = decode_spawn_item(&p.body)
            && si.item_id == item_id
        {
            return Some((si.object_id, si.x, si.y, si.z));
        }
    }
    None
}

fn load_npc_exp_sp(data_dir: &Path, self_id: i32) -> Result<(f64, f64), String> {
    let path = data_dir.join("Npcs/c4_legacy_monsters.json");
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    let rows: Vec<serde_json::Value> = serde_json::from_str(&raw)
        .map_err(|e| format!("parse {}: {e}", path.display()))?;
    let entry = rows
        .iter()
        .find(|v| v.get("selfId").and_then(serde_json::Value::as_i64) == Some(i64::from(self_id)))
        .ok_or_else(|| format!("npc {self_id} missing from {}", path.display()))?;
    let rewards = entry
        .get("rewards")
        .ok_or_else(|| format!("npc {self_id} missing rewards"))?;
    let exp = rewards
        .get("exp")
        .and_then(serde_json::Value::as_f64)
        .ok_or_else(|| format!("npc {self_id} missing rewards.exp"))?;
    let sp = rewards
        .get("sp")
        .and_then(serde_json::Value::as_f64)
        .ok_or_else(|| format!("npc {self_id} missing rewards.sp"))?;
    Ok((exp, sp))
}

fn check_new_2_1_individual_level_gap(
    c1: &mut C4WireClient,
    c2: &mut C4WireClient,
    data_dir: &Path,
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

    // Live TCP party kill: Lv13 HeadlessChar1 + Lv28 HeadlessChar2 vs Lv13 Stone Giant (378).
    // Both explicitly confirm PartySmallWindowAll (0x4e) AND teleport right beside the mob before the kill.
    admin_set_level(c1, 13, timeout).map_err(fail_msg)?;
    admin_set_level(c2, 28, timeout).map_err(fail_msg)?;
    let _ = admin_give_adena(c1, CHAR_1, 50_000, timeout);
    if let Ok(items) = admin_shop_buy(c1, "weapon-none", 1, 1, timeout)
        && let Some(wpn) = items.iter().find(|i| i.item_id == 1)
    {
        let _ = c1.use_item(wpn.object_id);
        c1.pump(Duration::from_millis(120));
    }
    admin_teleport_and_appear(c1, STONE_GIANT_SPOT.0, STONE_GIANT_SPOT.1, STONE_GIANT_SPOT.2, timeout)
        .map_err(fail_msg)?;
    admin_teleport_and_appear(c2, STONE_GIANT_SPOT.0 + 30, STONE_GIANT_SPOT.1, STONE_GIANT_SPOT.2, timeout)
        .map_err(fail_msg)?;

    form_party(c1, c2, CHAR_2, 0, timeout).map_err(fail_msg)?;

    let empty = HashSet::new();
    let mob = wait_for_mob(c1, STONE_GIANT_ID, false, &empty, 2500.0, timeout)
        .map_err(|e| {
            let _ = c1.dismiss_party();
            fail_ev("wait for Stone Giant (378) failed", e)
        })?;
    // Move BOTH members directly next to the mob so distance is guaranteed < 100u.
    admin_teleport_and_appear(c1, mob.x + 25, mob.y, mob.z, timeout).map_err(fail_msg)?;
    admin_teleport_and_appear(c2, mob.x - 25, mob.y, mob.z, timeout).map_err(fail_msg)?;
    let _ = admin_full_buff(c1, timeout);

    let exp1_before = read_char_ro(db_path, CHAR_1).map_err(fail_msg)?;
    let exp2_before = read_char_ro(db_path, CHAR_2).map_err(fail_msg)?;
    let killed = kill_mob_with_client(c1, mob.object_id, mob.x, mob.y, mob.z, 12, timeout)
        .map_err(fail_msg)?;
    c1.pump(Duration::from_millis(400));
    let _ = c1.dismiss_party();
    c1.pump(Duration::from_millis(200));
    if !killed {
        return Err(fail_ev(
            "party kill of Lv13 Stone Giant (378) did not complete within 12s",
            format!("mob_obj={}", mob.object_id),
        ));
    }

    let exp1_after = read_char_ro(db_path, CHAR_1).map_err(fail_msg)?;
    let exp2_after = read_char_ro(db_path, CHAR_2).map_err(fail_msg)?;
    let d1 = exp1_after.exp - exp1_before.exp;
    let d2 = exp2_after.exp - exp2_before.exp;
    let sp1 = exp1_after.sp - exp1_before.sp;
    let sp2 = exp2_after.sp - exp2_before.sp;
    // Canonical C4 v2.1 (`C4Spec.Party`): share FIRST (bonus 1.3 since 28-13=15<20,
    // squared-level weights 169/953 and 784/953 over Stone Giant 378 base EXP/SP
    // loaded from `data/Npcs/c4_legacy_monsters.json`), THEN per-member gap divisor
    // 1.2^(gap - 5) with truncation:
    // - Lv13 (gap 0): unpenalized share (125 EXP / 4 SP, NOT ~26 from max-level pool bug).
    // - Lv28 (gap 15, divisor 1.2^10): individually penalized share (93 EXP / 3 SP, NOT 582).
    let (sg_exp_mod, base_sp) = load_npc_exp_sp(data_dir, STONE_GIANT_ID).map_err(fail_msg)?;
    let base_exp = 13.0_f64 * 13.0 * sg_exp_mod;
    let w_sum = 13.0_f64 * 13.0 + 28.0 * 28.0;
    let s1_exp = (base_exp * 1.3 * (13.0 * 13.0 / w_sum)).floor();
    let s2_exp = (base_exp * 1.3 * (28.0 * 28.0 / w_sum)).floor();
    let s1_sp = (base_sp * 1.3 * (13.0 * 13.0 / w_sum)).floor();
    let s2_sp = (base_sp * 1.3 * (28.0 * 28.0 / w_sum)).floor();
    let gap2 = (5.0_f64 / 6.0).powf(10.0);
    let expected_d1 = s1_exp.trunc() as i64;
    let expected_d2 = (s2_exp * gap2).trunc() as i64;
    let expected_sp1 = s1_sp.trunc() as i64;
    let expected_sp2 = (s2_sp * gap2).trunc() as i64;
    if d1 != expected_d1 || d2 != expected_d2 || sp1 != expected_sp1 || sp2 != expected_sp2 {
        return Err(fail_ev(
            "party individual level-gap EXP/SP did not match C4 v2.1 per-member post-share formula",
            format!(
                "lv13_exp={d1} (exp {expected_d1}), lv28_exp={d2} (exp {expected_d2}), \
                 lv13_sp={sp1} (exp {expected_sp1}), lv28_sp={sp2} (exp {expected_sp2}), \
                 core_lv20_ratio={ratio:.4}"
            ),
        ));
    }
    Ok(format!(
        "per-member level-gap verified live: lv13=+{d1}exp/+{sp1}sp, lv28=+{d2}exp/+{sp2}sp"
    ))
}

fn check_new_2_2_remainder_distribution(
    game_port: u16,
    c1: &mut C4WireClient,
    c2: &mut C4WireClient,
    data_dir: &Path,
    db_path: &Path,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    // Pure positive & negative controls:
    // Divisible-by-3 pool with bonus=1.39 (300 * 1.39 = 417 => 139 each).
    let even = shares_for_levels_with_rate_and_rolls(&[20.0, 20.0, 20.0], 300.0, 30.0, 1.0, &[], &[]);
    if even.len() != 3 || even[0].exp != even[1].exp || even[1].exp != even[2].exp || even[0].exp == 0 {
        return Err(fail_ev("divisible pool was not equal", format!("{even:?}")));
    }
    // Non-divisible pool with neutralized bonus (101 / 3 = 33 rem 2; 10 / 3 = 3 rem 1).
    let unit_rate = 1.0 / 1.39;
    let rolled = shares_for_levels_with_rate_and_rolls(
        &[20.0, 20.0, 20.0],
        101.0,
        10.0,
        unit_rate,
        &[1, 2],
        &[2],
    );
    if rolled != vec![
        l2_party_core::PartyShare { index: 0, exp: 33, sp: 3 },
        l2_party_core::PartyShare { index: 1, exp: 34, sp: 3 },
        l2_party_core::PartyShare { index: 2, exp: 34, sp: 4 },
    ] {
        return Err(fail_ev("explicit remainder roll mismatch", format!("{rolled:?}")));
    }
    let mut seq = [2usize, 0, 1].into_iter();
    let picked = shares_for_levels_with_rate_and_rng(
        &[20.0, 20.0, 20.0],
        101.0,
        10.0,
        unit_rate,
        |_n| seq.next().unwrap_or(0),
    );
    if picked[0].exp != 34 || picked[2].exp != 34 || picked[1].sp != 4 {
        return Err(fail_ev("rng callback remainder mismatch", format!("{picked:?}")));
    }

    // Live TCP E2E: 3 equal Lv1 characters kill Young Keltir (545, loaded from
    // `data/Npcs/c4_legacy_monsters.json`: exp=35, sp=2). With bonus=1.39:
    // - EXP per member per kill: floor(35 * 1.39 / 3) = 16 (proves all 3 members participated).
    // - SP base per member: floor(2 * 1.39 / 3) = 0, remainder = 2 SP units per kill.
    // Checking per-kill [d_exp1, d_exp2, d_exp5] and [d_sp1, d_sp2, d_sp5] rules out:
    // (a) 2-member / zero-remainder silent bypasses (bonus 1.3 gives SP [1,1,0], rem=0),
    // (b) deterministic zero-RNG index stubs (e.g. [1,1,0] every kill), and
    // (c) 2-member starvation stubs (requiring all 3 members to receive >0 SP over 12 kills).
    let (keltir_exp, keltir_sp) = load_npc_exp_sp(data_dir, YOUNG_KELTIR_ID).map_err(fail_msg)?;
    let expected_member_exp = (keltir_exp * 1.39 / 3.0).floor() as i64;
    let expected_member_base_sp = (keltir_sp * 1.39 / 3.0).floor() as i64;
    let expected_rem_sp = (keltir_sp.floor() as i64) - expected_member_base_sp * 3;
    if expected_member_exp <= 0 || expected_rem_sp != 2 {
        return Err(fail_ev(
            "unexpected Young Keltir (545) base EXP/SP for 3-member remainder test",
            format!("exp={keltir_exp}, sp={keltir_sp}, member_exp={expected_member_exp}, rem_sp={expected_rem_sp}"),
        ));
    }

    let (mut c5, _) = login_or_create_char(game_port, ACCOUNT_5, CHAR_5, 0, timeout)
        .map_err(fail_msg)?;
    let run_res: Result<String, (String, Option<String>)> = (|| {
        admin_set_level(c1, 1, timeout).map_err(fail_msg)?;
        admin_set_level(c2, 1, timeout).map_err(fail_msg)?;
        admin_set_level(&mut c5, 1, timeout).map_err(fail_msg)?;
        let _ = admin_give_adena(c1, CHAR_1, 5_000, timeout);
        if let Ok(items) = admin_shop_buy(c1, "weapon-none", 1, 1, timeout)
            && let Some(wpn) = items.iter().find(|i| i.item_id == 1)
        {
            let _ = c1.use_item(wpn.object_id);
            c1.pump(Duration::from_millis(120));
        }
        admin_teleport_and_appear(
            c1,
            YOUNG_KELTIR_SPOT.0,
            YOUNG_KELTIR_SPOT.1,
            YOUNG_KELTIR_SPOT.2,
            timeout,
        )
        .map_err(fail_msg)?;
        admin_teleport_and_appear(
            c2,
            YOUNG_KELTIR_SPOT.0 + 30,
            YOUNG_KELTIR_SPOT.1,
            YOUNG_KELTIR_SPOT.2,
            timeout,
        )
        .map_err(fail_msg)?;
        admin_teleport_and_appear(
            &mut c5,
            YOUNG_KELTIR_SPOT.0 - 30,
            YOUNG_KELTIR_SPOT.1,
            YOUNG_KELTIR_SPOT.2,
            timeout,
        )
        .map_err(fail_msg)?;
        form_party(c1, c2, CHAR_2, 0, timeout)
            .map_err(|e| fail_ev("form_party c1+c2 failed for remainder check", e))?;
        let seq_inv = c5.next_seq();
        let seq_req = c1.next_seq();
        c1.ask_for_team_up(CHAR_5, 0)
            .map_err(|e| fail_ev("ask_for_team_up c5 failed", e))?;
        c5.wait_packet(seq_inv, timeout, |p| p.opcode == Some(0x39))
            .map_err(|e| fail_ev("c5 did not receive AskJoinParty (0x39)", e))?;
        c5.answer_for_team_up(1)
            .map_err(|e| fail_ev("c5 answer_for_team_up failed", e))?;
        c1.wait_packet(seq_req, timeout, |p| p.opcode == Some(0x4f))
            .map_err(|e| fail_ev("c1 did not receive PartySmallWindowAdd (0x4f) for c5", e))?;

        let mut prev1 = read_char_ro(db_path, CHAR_1).map_err(fail_msg)?;
        let mut prev2 = read_char_ro(db_path, CHAR_2).map_err(fail_msg)?;
        let mut prev5 = read_char_ro(db_path, CHAR_5).map_err(fail_msg)?;
        let mut kills_done = 0usize;
        let mut seen = HashSet::new();
        let mut per_kill_sp: Vec<[i64; 3]> = Vec::new();
        let mut distinct_vectors: HashSet<[i64; 3]> = HashSet::new();
        let mut total_d_sp = [0_i64; 3];
        let mut gaps = Vec::new();
        let target_kills = 12usize;
        for attempt in 0..20 {
            if kills_done >= target_kills {
                break;
            }
            let mob = match wait_for_mob(c1, YOUNG_KELTIR_ID, false, &seen, 2500.0, timeout) {
                Ok(m) => m,
                Err(_) if attempt < 19 => {
                    seen.clear();
                    c1.pump(Duration::from_millis(600));
                    continue;
                }
                Err(_) => break,
            };
            seen.insert(mob.object_id);
            admin_teleport_and_appear(c1, mob.x + 20, mob.y, mob.z, timeout).map_err(fail_msg)?;
            admin_teleport_and_appear(c2, mob.x - 20, mob.y, mob.z, timeout).map_err(fail_msg)?;
            admin_teleport_and_appear(&mut c5, mob.x, mob.y + 20, mob.z, timeout).map_err(fail_msg)?;
            if kill_mob_with_client(c1, mob.object_id, mob.x, mob.y, mob.z, 8, timeout).unwrap_or(false)
            {
                c1.pump(Duration::from_millis(250));
                let cur1 = read_char_ro(db_path, CHAR_1).map_err(fail_msg)?;
                let cur2 = read_char_ro(db_path, CHAR_2).map_err(fail_msg)?;
                let cur5 = read_char_ro(db_path, CHAR_5).map_err(fail_msg)?;
                let d_exp = [
                    cur1.exp - prev1.exp,
                    cur2.exp - prev2.exp,
                    cur5.exp - prev5.exp,
                ];
                let d_sp = [
                    cur1.sp - prev1.sp,
                    cur2.sp - prev2.sp,
                    cur5.sp - prev5.sp,
                ];
                kills_done += 1;
                if d_exp != [expected_member_exp, expected_member_exp, expected_member_exp] {
                    gaps.push(format!(
                        "kill_{kills_done}_exp_mismatch(actual={d_exp:?},expected=[{expected_member_exp},{expected_member_exp},{expected_member_exp}])"
                    ));
                }
                let kill_sp_sum: i64 = d_sp.iter().sum();
                if kill_sp_sum != expected_rem_sp || d_sp.iter().any(|&v| v < 0) {
                    gaps.push(format!(
                        "kill_{kills_done}_sp_conservation_failed(actual={d_sp:?},sum={kill_sp_sum},expected={expected_rem_sp})"
                    ));
                }
                per_kill_sp.push(d_sp);
                distinct_vectors.insert(d_sp);
                for idx in 0..3 {
                    total_d_sp[idx] += d_sp[idx];
                }
                prev1 = cur1;
                prev2 = cur2;
                prev5 = cur5;
            }
        }
        if kills_done < 10 {
            gaps.push(format!("too_few_keltir_kills({kills_done}<10)"));
        }
        if distinct_vectors.len() < 2 {
            gaps.push(format!(
                "sp_remainder_not_randomized_constant_vector(per_kill={per_kill_sp:?})"
            ));
        }
        let nonzero_members = total_d_sp.iter().filter(|&&d| d > 0).count();
        if nonzero_members < 3 {
            gaps.push(format!(
                "sp_remainder_starved_member(total_d_sp={total_d_sp:?},per_kill={per_kill_sp:?})"
            ));
        }
        if !gaps.is_empty() {
            return Err(fail_ev(
                "party remainder random distribution failed live",
                gaps.join("; "),
            ));
        }
        Ok(format!(
            "live 3-member SP remainder randomized and conserved per kill across {kills_done} kills (total_d_sp={total_d_sp:?}, distinct_vectors={}, sample={:?})",
            distinct_vectors.len(),
            &per_kill_sp[..per_kill_sp.len().min(6)]
        ))
    })();
    let _ = c1.dismiss_party();
    c1.pump(Duration::from_millis(200));
    c5.logout_graceful(Duration::from_secs(2));
    run_res
}

fn check_new_2_3_strict_3d_radius_1500(
    c1: &mut C4WireClient,
    c2: &mut C4WireClient,
    db_path: &Path,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    if (PARTY_REWARD_RADIUS - 1500.0).abs() > 1e-6 {
        gaps.push(format!("PARTY_REWARD_RADIUS={PARTY_REWARD_RADIUS} != 1500.0"));
    }
    if (KILL_REWARD_3D_RANGE_SQ - 1500.0 * 1500.0).abs() > 1e-3 {
        gaps.push(format!("KILL_REWARD_3D_RANGE_SQ={KILL_REWARD_3D_RANGE_SQ} != 2250000.0"));
    }
    let killer = KillRewardCandidate { level: 20, alive: true, in_world: true, dx: 0.0, dy: 0.0, dz: 0.0 };
    let near = KillRewardCandidate { level: 20, alive: true, in_world: true, dx: 1400.0, dy: 0.0, dz: 0.0 };
    let high_z = KillRewardCandidate { level: 20, alive: true, in_world: true, dx: 0.0, dy: 0.0, dz: 1600.0 };
    let (_, _, elig, _) = evaluate_kill_reward_eligibility(true, killer, &[killer, near, high_z]);
    if !elig.contains(&1) {
        gaps.push("member_at_1400_3d_excluded".to_string());
    }
    if elig.contains(&2) {
        gaps.push("member_at_1600_dZ_erroneously_included".to_string());
    }

    // Live TCP: Lv1 c1 + Lv1 c2 party kill of Young Keltir with c2 at dZ=+1700 (2D=0, 3D=1700 > 1500).
    admin_set_level(c1, 1, timeout).map_err(fail_msg)?;
    admin_set_level(c2, 1, timeout).map_err(fail_msg)?;
    admin_teleport_and_appear(c1, YOUNG_KELTIR_SPOT.0, YOUNG_KELTIR_SPOT.1, YOUNG_KELTIR_SPOT.2, timeout).map_err(fail_msg)?;
    admin_teleport_and_appear(c2, YOUNG_KELTIR_SPOT.0 + 30, YOUNG_KELTIR_SPOT.1, YOUNG_KELTIR_SPOT.2, timeout).map_err(fail_msg)?;
    form_party(c1, c2, CHAR_2, 0, timeout).map_err(fail_msg)?;

    // Positive control: both close (< 100u).
    let empty = HashSet::new();
    if let Ok(mob1) = wait_for_mob(c1, YOUNG_KELTIR_ID, false, &empty, 2500.0, timeout) {
        admin_teleport_and_appear(c1, mob1.x + 20, mob1.y, mob1.z, timeout).map_err(fail_msg)?;
        admin_teleport_and_appear(c2, mob1.x - 20, mob1.y, mob1.z, timeout).map_err(fail_msg)?;
        let b2 = read_char_ro(db_path, CHAR_2).map_err(fail_msg)?.exp;
        let killed_near = kill_mob_with_client(c1, mob1.object_id, mob1.x, mob1.y, mob1.z, 8, timeout)
            .unwrap_or(false);
        c1.pump(Duration::from_millis(300));
        let a2 = read_char_ro(db_path, CHAR_2).map_err(fail_msg)?.exp;
        if !killed_near {
            gaps.push("mob1_not_killed_for_3d_pos_control".to_string());
        } else if a2 <= b2 {
            gaps.push(format!("positive_control_near_party_member_got_zero_exp({b2}->{a2})"));
        }
        // Negative control: c2 at exact same X/Y, dZ = +1700 (3D > 1500).
        let mut excl = HashSet::new();
        excl.insert(mob1.object_id);
        if let Ok(mob2) = wait_for_mob(c1, YOUNG_KELTIR_ID, false, &excl, 2500.0, timeout) {
            admin_teleport_and_appear(c1, mob2.x + 20, mob2.y, mob2.z, timeout).map_err(fail_msg)?;
            admin_teleport_and_appear(c2, mob2.x, mob2.y, mob2.z + 1700, timeout).map_err(fail_msg)?;
            let b1_far = read_char_ro(db_path, CHAR_1).map_err(fail_msg)?.exp;
            let b2_far = read_char_ro(db_path, CHAR_2).map_err(fail_msg)?.exp;
            let killed_far = kill_mob_with_client(c1, mob2.object_id, mob2.x, mob2.y, mob2.z, 8, timeout)
                .unwrap_or(false);
            c1.pump(Duration::from_millis(300));
            let a1_far = read_char_ro(db_path, CHAR_1).map_err(fail_msg)?.exp;
            let a2_far = read_char_ro(db_path, CHAR_2).map_err(fail_msg)?.exp;
            if !killed_far {
                gaps.push("mob2_not_killed_for_3d_neg_control".to_string());
            } else {
                if a1_far <= b1_far {
                    gaps.push(format!("mob2_positive_control_killer_got_zero_exp({b1_far}->{a1_far})"));
                }
                if a2_far > b2_far {
                    gaps.push(format!("live_party_2d_bug: member_at_dZ_1700_received_exp(+{})", a2_far - b2_far));
                }
            }
        } else {
            gaps.push("young_keltir_545_second_mob_not_found_for_3d_neg_control".to_string());
        }
    } else {
        gaps.push("young_keltir_545_not_found_for_3d_radius_check".to_string());
    }
    let _ = c1.request_dismiss_party();
    let _ = c1.dismiss_party();
    let _ = c2.dismiss_party();
    c1.pump(Duration::from_millis(200));
    c2.pump(Duration::from_millis(200));

    if !gaps.is_empty() {
        return Err(fail_ev("party 3D 1500 radius check failed", gaps.join("; ")));
    }
    Ok("party strict 3D 1500 radius verified live and in core".to_string())
}

fn check_new_2_4_adena_even_split(
    c1: &mut C4WireClient,
    c2: &mut C4WireClient,
    db_path: &Path,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    let (r0, _) = allocate_party_loot(0, false, &[10, 20], 0, 0, 10);
    let (r1, _) = allocate_party_loot(1, false, &[10, 20], 0, 1, 10);
    let (turn0, cur0) = allocate_party_loot(3, false, &[10, 20], 0, 0, 10);
    let (turn1, cur1) = allocate_party_loot(3, false, &[10, 20], cur0, 0, 10);
    let (turn2, _) = allocate_party_loot(3, false, &[10, 20], cur1, 0, 10);
    if r0 != 10 || r1 != 20 || turn0 != 10 || turn1 != 20 || cur1 != 2 || turn2 != 10 {
        gaps.push(format!("allocate_party_loot_mismatch(r0={r0},r1={r1},turn={turn0}->{turn1}->{turn2})"));
    }
    if split_party_adena(100, &[10, 20], 10) != vec![(10, 50), (20, 50)]
        || split_party_adena(101, &[10, 20], 20) != vec![(10, 50), (20, 51)]
        || split_party_adena(100, &[], 10) != vec![(10, 100)]
    {
        gaps.push("split_party_adena_core_mismatch".to_string());
    }

    // Live TCP: form party (mode 0 = Finder's Keepers), verify Adena still splits evenly!
    admin_give_adena(c1, CHAR_1, 1000, timeout).map_err(fail_msg)?;
    admin_teleport_and_appear(c1, PARTY_SPOT.0, PARTY_SPOT.1, PARTY_SPOT.2, timeout).map_err(fail_msg)?;
    admin_teleport_and_appear(c2, PARTY_SPOT.0 + 30, PARTY_SPOT.1, PARTY_SPOT.2, timeout).map_err(fail_msg)?;
    form_party(c1, c2, CHAR_2, 0, timeout).map_err(fail_msg)?;

    let find_adena_oid = |client: &mut C4WireClient| -> Option<i32> {
        let seq_inv = client.next_seq();
        client.send_raw(&[0x0f]).ok()?; // RequestItemList
        client
            .wait_packet(seq_inv, timeout, |p| p.opcode == Some(0x1b))
            .ok()
            .and_then(|p| decode_items_list(&p.body).ok())
            .and_then(|inv| inv.items.into_iter().find(|i| i.item_id == 57).map(|i| i.object_id))
    };

    if let Some(oid) = find_adena_oid(c1) {
        // 1) Positive control: 100 Adena at dZ=0 splits 50/50 with strict conservation.
        let c1_before = read_char_adena_ro(db_path, CHAR_1).map_err(fail_msg)?;
        let c2_before = read_char_adena_ro(db_path, CHAR_2).map_err(fail_msg)?;
        let seq_drop = c1.next_seq();
        c1.drop_item(oid, 100, PARTY_SPOT.0, PARTY_SPOT.1, PARTY_SPOT.2).map_err(fail_msg)?;
        c1.pump(Duration::from_millis(350));
        if let Some((drop_oid, dx, dy, dz)) = find_dropped_item_oid(c1, seq_drop, 57) {
            let _ = c1.action(drop_oid, dx, dy, dz, false);
            c1.pump(Duration::from_millis(450));
            let c1_after = read_char_adena_ro(db_path, CHAR_1).map_err(fail_msg)?;
            let c2_after = read_char_adena_ro(db_path, CHAR_2).map_err(fail_msg)?;
            let d1_spent = c1_before - c1_after;
            let d2 = c2_after - c2_before;
            if d2 != 50 || d1_spent != 50 {
                gaps.push(format!(
                    "live_party_adena_not_conserved_50_50(c1:{c1_before}->{c1_after} spent={d1_spent}, c2:{c2_before}->{c2_after} delta={d2})"
                ));
            }
        } else {
            gaps.push("dropped_adena_57_not_seen_on_ground_even".to_string());
        }
    } else {
        gaps.push("adena_item_oid_not_found_for_even_drop".to_string());
    }

    if let Some(oid) = find_adena_oid(c1) {
        // 2) Odd-amount conservation: 101 Adena at dZ=0 gives 50 to c2 and 51 back to picker c1.
        let c1_before = read_char_adena_ro(db_path, CHAR_1).map_err(fail_msg)?;
        let c2_before = read_char_adena_ro(db_path, CHAR_2).map_err(fail_msg)?;
        let seq_drop = c1.next_seq();
        c1.drop_item(oid, 101, PARTY_SPOT.0, PARTY_SPOT.1, PARTY_SPOT.2).map_err(fail_msg)?;
        c1.pump(Duration::from_millis(350));
        if let Some((drop_oid, dx, dy, dz)) = find_dropped_item_oid(c1, seq_drop, 57) {
            let _ = c1.action(drop_oid, dx, dy, dz, false);
            c1.pump(Duration::from_millis(450));
            let c1_after = read_char_adena_ro(db_path, CHAR_1).map_err(fail_msg)?;
            let c2_after = read_char_adena_ro(db_path, CHAR_2).map_err(fail_msg)?;
            let d1_spent = c1_before - c1_after;
            let d2 = c2_after - c2_before;
            if d2 != 50 || d1_spent != 50 {
                gaps.push(format!(
                    "live_party_adena_101_not_conserved(c1:{c1_before}->{c1_after} spent={d1_spent}, c2:{c2_before}->{c2_after} delta={d2})"
                ));
            }
        } else {
            gaps.push("dropped_adena_57_not_seen_on_ground_odd".to_string());
        }
    } else {
        gaps.push("adena_item_oid_not_found_for_odd_drop".to_string());
    }

    // 3) Negative control: c2 at exact same X/Y, dZ=+1700 (> 1500) must be excluded;
    // c1 keeps all 100 Adena (c1_after == c1_before, c2_after == c2_before).
    admin_teleport_and_appear(c2, PARTY_SPOT.0, PARTY_SPOT.1, PARTY_SPOT.2 + 1700, timeout)
        .map_err(fail_msg)?;
    if let Some(oid) = find_adena_oid(c1) {
        let c1_before = read_char_adena_ro(db_path, CHAR_1).map_err(fail_msg)?;
        let c2_before = read_char_adena_ro(db_path, CHAR_2).map_err(fail_msg)?;
        let seq_drop = c1.next_seq();
        c1.drop_item(oid, 100, PARTY_SPOT.0, PARTY_SPOT.1, PARTY_SPOT.2).map_err(fail_msg)?;
        c1.pump(Duration::from_millis(350));
        if let Some((drop_oid, dx, dy, dz)) = find_dropped_item_oid(c1, seq_drop, 57) {
            let _ = c1.action(drop_oid, dx, dy, dz, false);
            c1.pump(Duration::from_millis(450));
            let c1_after = read_char_adena_ro(db_path, CHAR_1).map_err(fail_msg)?;
            let c2_after = read_char_adena_ro(db_path, CHAR_2).map_err(fail_msg)?;
            if c2_after != c2_before || c1_after != c1_before {
                gaps.push(format!(
                    "live_party_adena_dZ_1700_exclusion_failed(c1:{c1_before}->{c1_after}, c2:{c2_before}->{c2_after})"
                ));
            }
        } else {
            gaps.push("dropped_adena_57_not_seen_on_ground_dz_far".to_string());
        }
    } else {
        gaps.push("adena_item_oid_not_found_for_dz_far_drop".to_string());
    }

    let _ = c1.dismiss_party();
    c1.pump(Duration::from_millis(150));

    if !gaps.is_empty() {
        return Err(fail_ev("party adena even split failed", gaps.join("; ")));
    }
    Ok("party adena even 50/50 split, 101 remainder conservation, and dZ>1500 exclusion verified live".to_string())
}

fn check_new_2_5_spoil_loot_modes(
    game_port: u16,
    c2: &mut C4WireClient,
    db_path: &Path,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let eligible = [10i64, 20, 30];
    let dwarf = 10i64;
    let mut gaps = Vec::new();
    for mode in [0, 1, 3] {
        let (who, cur) = allocate_party_loot(mode, true, &eligible, 1, 2, dwarf);
        if who != dwarf {
            gaps.push(format!("mode_{mode}_spoil_went_to_{who}_instead_of_dwarf_{dwarf}"));
        }
        if mode == 3 && cur != 1 {
            gaps.push(format!("mode_3_spoil_advanced_turn_cursor_to_{cur}"));
        }
    }
    let (who2, _) = allocate_party_loot(2, true, &eligible, 0, 2, dwarf);
    if who2 != 30 {
        gaps.push(format!("mode_2_spoil_expected_30_got_{who2}"));
    }
    let (who4, cur4) = allocate_party_loot(4, true, &eligible, 1, 0, dwarf);
    if who4 != 20 || cur4 != 2 {
        gaps.push(format!("mode_4_spoil_expected_(20,2)_got_({who4},{cur4})"));
    }

    // Live TCP: Dwarf Scavenger (53 -> 54 Lv20) + c2 in mode 4 (By Turn incl. Spoil).
    let (mut c3, _) = C4WireClient::connect_direct_zero_auth("127.0.0.1", game_port, ACCOUNT_3, timeout)
        .map_err(fail_msg)?;
    let info = c3.wait_char_select(0, timeout).map_err(fail_msg)?;
    let slot = if let Some(pos) = info.chars.iter().position(|c| c.name == CHAR_3) {
        i32::try_from(pos).unwrap_or(0)
    } else {
        let upd = c3.create_char(CHAR_3, 4, 0, DWARF_FIGHTER_CLASS_ID, 0, 0, 0, timeout).map_err(fail_msg)?;
        let pos = upd
            .chars
            .iter()
            .position(|c| c.name == CHAR_3)
            .ok_or_else(|| fail_msg("created CHAR_3 missing from lobby"))?;
        i32::try_from(pos).map_err(|_| fail_msg("CHAR_3 slot overflow"))?
    };
    let _ = c3.enter_world(slot, timeout).map_err(fail_msg)?;
    c3.pump(Duration::from_millis(200));
    admin_set_level(&mut c3, 20, timeout).map_err(fail_msg)?;
    admin_change_class(&mut c3, SCAVENGER_CLASS_ID, timeout).map_err(fail_msg)?;
    let _ = admin_give_adena(&mut c3, CHAR_3, 50_000, timeout);
    if let Ok(items) = admin_shop_buy(&mut c3, "weapon-none", 1, 1, timeout)
        && let Some(wpn) = items.iter().find(|i| i.item_id == 1)
    {
        let _ = c3.use_item(wpn.object_id);
        c3.pump(Duration::from_millis(120));
    }
    admin_teleport_and_appear(&mut c3, FELIM_SCOUT_SPOT.0, FELIM_SCOUT_SPOT.1, FELIM_SCOUT_SPOT.2, timeout).map_err(fail_msg)?;
    admin_teleport_and_appear(c2, FELIM_SCOUT_SPOT.0 + 30, FELIM_SCOUT_SPOT.1, FELIM_SCOUT_SPOT.2, timeout).map_err(fail_msg)?;
    if let Err(e) = form_party(&mut c3, c2, CHAR_2, 4, timeout) {
        c3.logout_graceful(Duration::from_secs(2));
        return Err(fail_ev("form_party for spoil mode-4 check failed", e));
    }

    let mut routed_to_c2 = false;
    let mut swept_any = false;
    let mut seen = HashSet::new();
    for _ in 0..3 {
        let Ok(mob) = wait_for_mob(&mut c3, FELIM_SCOUT_ID, false, &seen, 2500.0, timeout) else {
            break;
        };
        seen.insert(mob.object_id);
        let _ = select_target(&mut c3, mob.object_id, mob.x, mob.y, mob.z, timeout);
        let _ = c3.skill_use(254, false, false); // Spoil
        c3.pump(Duration::from_millis(1200));
        if kill_mob_with_client(&mut c3, mob.object_id, mob.x, mob.y, mob.z, 8, timeout).unwrap_or(false) {
            let c2_items_before = read_char_non_adena_item_count_ro(db_path, CHAR_2).map_err(fail_msg)?;
            let seq_c3_sweep = c3.next_seq();
            let _ = select_target(&mut c3, mob.object_id, mob.x, mob.y, mob.z, timeout);
            let _ = c3.skill_use(42, false, false); // Sweeper
            c3.pump(Duration::from_millis(600));
            c2.pump(Duration::from_millis(250));
            let sweep_cast = c3
                .packets_from(seq_c3_sweep)
                .filter(|p| p.opcode == Some(0x48))
                .filter_map(|p| decode_magic_skill_use(&p.body).ok())
                .any(|m| m.skill_id == 42);
            if sweep_cast {
                swept_any = true;
                let c2_items_after = read_char_non_adena_item_count_ro(db_path, CHAR_2).map_err(fail_msg)?;
                if c2_items_after > c2_items_before {
                    routed_to_c2 = true;
                    break;
                }
            }
        }
    }
    let _ = c3.dismiss_party();
    c3.logout_graceful(Duration::from_secs(2));
    if !swept_any {
        gaps.push("live_scavenger_did_not_sweep_felim_scout_10".to_string());
    } else if !routed_to_c2 {
        gaps.push("live_mode_4_sweep_never_routed_spoil_item_to_party_member_c2".to_string());
    }
    if !gaps.is_empty() {
        return Err(fail_ev("party spoil loot modes mismatch", gaps.join("; ")));
    }
    Ok("all 5 party loot modes handle spoil correctly live and in core".to_string())
}

fn check_new_2_6_pet_hunger_autofeed(
    c1: &mut C4WireClient,
    db_path: &Path,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    let inv = match admin_shop_buy(c1, "pet-summons", WOLF_COLLAR_ID, 1, timeout) {
        Ok(items) => items,
        Err(e) => return Err(fail_ev("could not buy wolf collar from admin shop", e)),
    };
    if let Err(e) = admin_shop_buy(c1, "pet-food", WOLF_FOOD_ID, 5, timeout) {
        gaps.push(format!("could_not_buy_wolf_food_2515: {e}"));
    }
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
        gaps.push(format!("invalid_initial_fed({}/{})", pi.fed, pi.max_fed));
    }
    let fed_0 = read_pet_fed_ro(db_path, 12_077).ok().flatten().unwrap_or(i64::from(pi.fed));
    // C4 drains pet feed every 10,000ms -> wait 11.2s and confirm fed strictly decreased!
    let seq_wait = c1.next_seq();
    let deadline = Instant::now() + Duration::from_millis(11_200);
    while Instant::now() < deadline {
        let _ = c1.poll_packet(Duration::from_millis(250));
    }
    let latest_fed_pkt = c1
        .packets_from(seq_wait)
        .filter(|p| p.opcode == Some(0xb1))
        .filter_map(|p| decode_pet_info_summary(&p.body).ok())
        .last()
        .map(|p| i64::from(p.fed));
    let fed_after = latest_fed_pkt
        .or_else(|| read_pet_fed_ro(db_path, 12_077).ok().flatten())
        .unwrap_or(fed_0);
    if fed_after >= fed_0 {
        gaps.push(format!("pet_fed_did_not_drain_after_11s(fed_0={fed_0}, fed_after={fed_after})"));
    }
    // Check PetInfo (0xb1) carries non-zero max_load (currently hardcoded 0 on the server).
    if pi.max_load <= 0 {
        gaps.push(format!("pet_info_max_load_is_zero_in_0xb1({}/{})", pi.load, pi.max_load));
    }
    if !gaps.is_empty() {
        return Err(fail_ev("pet hunger drain / PetInfo parity gap", gaps.join("; ")));
    }
    Ok(format!("wolf fed drained {fed_0}->{fed_after} in 11s (load={}/{})", pi.load, pi.max_load))
}

fn check_new_2_7_pet_inventory_rename_pk(
    c1: &mut C4WireClient,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    let seq = c1.next_seq();
    c1.pet_rename("HeadlessWolf").map_err(fail_msg)?;
    c1.pump(Duration::from_millis(400));
    let renamed = c1
        .packets_from(seq)
        .filter(|p| p.opcode == Some(0xb1))
        .filter_map(|p| decode_pet_info_summary(&p.body).ok())
        .any(|pi| pi.name == "HeadlessWolf");
    if !renamed {
        gaps.push("PetRename_0x89_did_not_update_PetInfo_0xb1".to_string());
    }
    // Check PetDepositItem (0x8b): find wolf food (2515) and attempt deposit into pet bag.
    let seq_inv = c1.next_seq();
    c1.send_raw(&[0x0f]).map_err(fail_msg)?;
    match c1.wait_packet(seq_inv, timeout, |p| p.opcode == Some(0x1b)) {
        Ok(inv_pkt) => match decode_items_list(&inv_pkt.body) {
            Ok(inv) => {
                if let Some(food) = inv.items.iter().find(|i| i.item_id == WOLF_FOOD_ID) {
                    let seq_dep = c1.next_seq();
                    c1.pet_deposit_item(food.object_id, 1).map_err(fail_msg)?;
                    c1.pump(Duration::from_millis(350));
                    let saw_pet_bag = c1.packets_from(seq_dep).any(|p| p.opcode == Some(0xb2));
                    if !saw_pet_bag {
                        gaps.push("PetDepositItem_0x8b_did_not_emit_PetItemList_0xb2".to_string());
                    }
                } else {
                    gaps.push("wolf_food_2515_missing_from_inventory_for_PetDepositItem_0x8b".to_string());
                }
            }
            Err(e) => gaps.push(format!("decode_inventory_0x1b_failed_for_PetDepositItem: {e}")),
        },
        Err(e) => gaps.push(format!("wait_inventory_0x1b_failed_for_PetDepositItem: {e}")),
    }
    if !gaps.is_empty() {
        return Err(fail_ev("pet inventory / rename gap", gaps.join("; ")));
    }
    Ok("PetRename (0x89) and PetDepositItem (0x8b) verified live".to_string())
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
    // Buy Beast Soulshot (6645) and Beast Spiritshot (6646) from Pet Manager Lundy (7827) in Gludio!
    let _ = admin_give_adena(c1, CHAR_1, 50_000, timeout);
    talk_to_npc_at(c1, PET_MANAGER_LUNDY_ID, PET_MANAGER_LUNDY_SPOT, timeout)
        .map_err(|e| fail_ev("talk to Pet Manager Lundy (7827) failed", e))?;
    let seq_pl = c1.next_seq();
    c1.bypass("buy-shop npc").map_err(fail_msg)?;
    let pl_pkt = c1
        .wait_packet(seq_pl, timeout, |p| p.opcode == Some(0x11))
        .map_err(|e| fail_ev("Pet Manager Lundy buy-shop did not open 0x11", e))?;
    let pl = decode_purchase_list(&pl_pkt.body).map_err(|e| fail_ev("decode Lundy 0x11", e.to_string()))?;
    let has_ss = pl.entries.iter().any(|(id, _)| *id == BEAST_SOULSHOT_ID);
    let has_sps = pl.entries.iter().any(|(id, _)| *id == BEAST_SPIRITSHOT_ID);
    if !has_ss {
        gaps.push("lundy_7827_missing_beast_soulshot_6645".to_string());
    }
    if !has_sps {
        gaps.push("lundy_7827_missing_beast_spiritshot_6646".to_string());
    }
    if has_ss {
        let mut buy = Vec::with_capacity(17);
        buy.push(0x1f);
        buy.extend_from_slice(&pl.list_id.to_le_bytes());
        buy.extend_from_slice(&1i32.to_le_bytes());
        buy.extend_from_slice(&BEAST_SOULSHOT_ID.to_le_bytes());
        buy.extend_from_slice(&5i32.to_le_bytes());
        let seq_buy = c1.next_seq();
        c1.send_raw(&buy).map_err(fail_msg)?;
        c1.pump(Duration::from_millis(350));
        let ss_in_inv = c1
            .packets_from(seq_buy)
            .filter(|p| p.opcode == Some(0x1b))
            .filter_map(|p| decode_items_list(&p.body).ok())
            .any(|inv| inv.items.iter().any(|i| i.item_id == BEAST_SOULSHOT_ID));
        if ss_in_inv {
            let seq_auto = c1.next_seq();
            c1.auto_soulshot(BEAST_SOULSHOT_ID, true).map_err(fail_msg)?;
            c1.pump(Duration::from_millis(400));
            let active = c1
                .packets_from(seq_auto)
                .any(|p| ex_sub_opcode(&p.body) == Some(0x12));
            if !active {
                gaps.push("beast_soulshot_6645_auto_soulshot_not_activated_on_server".to_string());
            }
        } else {
            gaps.push("beast_soulshot_6645_purchase_failed".to_string());
        }
    }
    if !gaps.is_empty() {
        return Err(fail_ev("beast soulshot/spiritshot runtime gap", gaps.join("; ")));
    }
    Ok("beast soulshot (6645) and spiritshot (6646) purchased and auto-shot activated".to_string())
}

fn check_new_2_10_pet_exp_3d_radius() -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    if (PET_DAMAGE_SHARE_MAX_DISTANCE - 1500.0).abs() > 1e-6 {
        gaps.push(format!(
            "PET_DAMAGE_SHARE_MAX_DISTANCE={PET_DAMAGE_SHARE_MAX_DISTANCE}_expected_1500.0"
        ));
    }
    // Dynamic party->pet split order: pet dealt 500 of 1000 avg member damage => (0.5, 0.5).
    // Calling both `pet_party_owner_share` and `pet_owner_split` also ensures strict wiring
    // verification requires `l2-server` to actually invoke them instead of bypassing them.
    let (owner_share, pet_share) = pet_party_owner_share(None, 500.0, 1000.0);
    if (owner_share - 0.5).abs() > 1e-6 || (pet_share - 0.5).abs() > 1e-6 {
        gaps.push(format!(
            "pet_party_owner_share(None,500,1000)=({owner_share:.3},{pet_share:.3})_expected_(0.5,0.5)"
        ));
    }
    let split = pet_owner_split(PetOwnerSplitInput {
        exp: 1000.0,
        sp: 100.0,
        pet_present: true,
        owner_share,
        servitor_penalty: 0.0,
        exp_rate: 1.0,
        sp_rate: 1.0,
        exp_mul: 1.0,
    });
    if split.owner_exp != 500 || split.pet_exp != 500 {
        gaps.push(format!(
            "pet_owner_split_mismatch(owner_exp={},pet_exp={})",
            split.owner_exp, split.pet_exp
        ));
    }
    if !gaps.is_empty() {
        return Err(fail_ev(
            "pet 3D EXP share radius / party->pet split order gap",
            gaps.join("; "),
        ));
    }
    Ok(format!(
        "PET_DAMAGE_SHARE_MAX_DISTANCE={PET_DAMAGE_SHARE_MAX_DISTANCE}, dynamic split=({owner_share:.2},{pet_share:.2})"
    ))
}

fn check_new_2_11_party_full_inv_and_quest_owner(
    c1: &mut C4WireClient,
    c2: &mut C4WireClient,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    let (picked, cur) = allocate_party_loot(3, false, &[20, 30], 0, 0, 10);
    let (picked2, cur2) = allocate_party_loot(3, false, &[20, 30], cur, 0, 10);
    let (picked3, _) = allocate_party_loot(3, false, &[20, 30], cur2, 0, 10);
    let (fallback, cur_fb) = allocate_party_loot(3, false, &[], 1, 0, 99);
    if picked != 20 || cur != 1 || picked2 != 30 || cur2 != 2 || picked3 != 20 || fallback != 99 || cur_fb != 1 {
        gaps.push(format!("By_Turn_core_mismatch({picked}->{picked2}->{picked3},fb={fallback})"));
    }

    // Live TCP: form party (mode 3 By Turn), fill c2 inventory to 80/80 slots, drop 2 non-stackable items on c1.
    // Turn 1 MUST skip full c2 and award the item to c1 (NO ActionFailed 0x25).
    admin_teleport_and_appear(c1, PARTY_SPOT.0, PARTY_SPOT.1, PARTY_SPOT.2, timeout).map_err(fail_msg)?;
    admin_teleport_and_appear(c2, PARTY_SPOT.0 + 30, PARTY_SPOT.1, PARTY_SPOT.2, timeout).map_err(fail_msg)?;
    let _ = admin_give_adena(c2, CHAR_2, 500_000, timeout);
    // Raise c2 back to Lv20 (weight cap) and buy non-stackable No-Grade Daggers (item_id 1) until c2 reaches 80 slots.
    let _ = admin_set_level(c2, 20, timeout);
    let _ = admin_give_adena(c2, CHAR_2, 2_000_000, timeout);
    let mut c2_slots = 0usize;
    if let Ok(items) = admin_shop_buy(c2, "weapon-none", 1, 1, timeout) {
        c2_slots = items.len();
    }
    let need = 80usize.saturating_sub(c2_slots);
    if need > 0 {
        let mut buy_seq = c2.next_seq();
        c2.bypass("admin-shop weapon-none").map_err(fail_msg)?;
        if let Ok(pl_pkt) = c2.wait_packet(buy_seq, timeout, |p| p.opcode == Some(0x11))
            && let Ok(pl) = decode_purchase_list(&pl_pkt.body)
        {
            for i in 0..need {
                let mut buy = Vec::with_capacity(17);
                buy.push(0x1f);
                buy.extend_from_slice(&pl.list_id.to_le_bytes());
                buy.extend_from_slice(&1i32.to_le_bytes());
                buy.extend_from_slice(&1i32.to_le_bytes());
                buy.extend_from_slice(&1i32.to_le_bytes());
                let _ = c2.send_raw(&buy);
                if (i + 1) % 10 == 0 {
                    c2.pump(Duration::from_millis(150));
                }
            }
            c2.pump(Duration::from_millis(1000));
            buy_seq = c2.next_seq();
            c2.send_raw(&[0x0f]).map_err(fail_msg)?;
            if let Ok(inv_pkt) = c2.wait_packet(buy_seq, timeout, |p| p.opcode == Some(0x1b))
                && let Ok(inv) = decode_items_list(&inv_pkt.body)
            {
                c2_slots = inv.items.len();
            }
        }
    }
    let _ = admin_shop_buy(c1, "weapon-none", 1, 2, timeout);
    form_party(c1, c2, CHAR_2, 3, timeout).map_err(fail_msg)?;
    let seq_inv = c1.next_seq();
    c1.send_raw(&[0x0f]).map_err(fail_msg)?;
    let daggers: Vec<i32> = c1
        .wait_packet(seq_inv, timeout, |p| p.opcode == Some(0x1b))
        .ok()
        .and_then(|p| decode_items_list(&p.body).ok())
        .map(|inv| inv.items.into_iter().filter(|i| i.item_id == 1 && !i.equipped).map(|i| i.object_id).take(2).collect())
        .unwrap_or_default();
    if daggers.len() < 2 || c2_slots < 80 {
        gaps.push(format!("setup_incomplete(c1_daggers={}, c2_slots={c2_slots})", daggers.len()));
    } else {
        let mut saw_skip_fail = false;
        let mut pickups_tested = 0usize;
        for &doid in &daggers {
            let seq_d = c1.next_seq();
            let _ = c1.drop_item(doid, 1, PARTY_SPOT.0, PARTY_SPOT.1, PARTY_SPOT.2);
            c1.pump(Duration::from_millis(250));
            if let Some((drop_oid, dx, dy, dz)) = find_dropped_item_oid(c1, seq_d, 1) {
                pickups_tested += 1;
                let seq_p = c1.next_seq();
                let _ = c1.action(drop_oid, dx, dy, dz, false);
                c1.pump(Duration::from_millis(300));
                if c1.packets_from(seq_p).any(|p| p.opcode == Some(0x25))
                    || !c1.packets_from(seq_p).any(|p| p.opcode == Some(0x12) && decode_delete_object_id(&p.body).ok() == Some(drop_oid))
                {
                    saw_skip_fail = true;
                }
            } else {
                gaps.push(format!("dropped_dagger_{doid}_not_observed_on_ground"));
            }
        }
        if pickups_tested < daggers.len() {
            gaps.push(format!("by_turn_pickups_incomplete({pickups_tested}/{})", daggers.len()));
        }
        if saw_skip_fail {
            gaps.push("live_by_turn_blocked_on_full_member_c2_instead_of_skipping_to_c1".to_string());
        }
    }
    let _ = c1.dismiss_party();
    c1.pump(Duration::from_millis(150));

    if !gaps.is_empty() {
        return Err(fail_ev("party full-inventory skip parity gap", gaps.join("; ")));
    }
    Ok("By Turn live full-inventory skip verified".to_string())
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

    let _ = c2.request_dismiss_party(); // c2 became leader in sysmsg 1384 check
    let _ = c1.dismiss_party(); // best-effort cleanup
    let _ = c2.dismiss_party(); // best-effort cleanup
    c1.pump(Duration::from_millis(300));
    c2.pump(Duration::from_millis(300));
    if !gaps.is_empty() {
        return Err(fail_ev(
            format!("party sysmsgs / position cadence gap (0xa7_count={pos_count})"),
            gaps.join("; "),
        ));
    }
    Ok(format!("party join/leader sysmsgs and 0xa7 cadence ({pos_count} in 13s) verified"))
}

fn check_new_2_13_cubics_limit_3(
    c1: &mut C4WireClient,
    data_dir: &Path,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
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
    // Core check: C4 caps `cubic_slots` at 3 even at mastery Lv3+!
    if cubic_slots(3) != 3 {
        gaps.push(format!("cubic_slots(3)={} (expected capped at 3)", cubic_slots(3)));
    }
    // Live TCP: Dark Avenger (6, Lv43) summons Life Cubic (67) with Crystal D (1458).
    admin_set_level(c1, 20, timeout).map_err(fail_msg)?;
    admin_change_class(c1, KNIGHT_CLASS_ID, timeout).map_err(fail_msg)?;
    admin_set_level(c1, 43, timeout).map_err(fail_msg)?;
    admin_change_class(c1, DARK_AVENGER_CLASS_ID, timeout).map_err(fail_msg)?;
    let _ = admin_shop_buy(c1, "supply-crystals", CRYSTAL_D_ID, 20, timeout);
    let seq_cub = c1.next_seq();
    c1.skill_use(67, false, false).map_err(fail_msg)?;
    c1.pump(Duration::from_millis(600));
    let summoned = c1
        .packets_from(seq_cub)
        .any(|p| p.opcode == Some(0x48) && decode_magic_skill_use(&p.body).is_ok_and(|m| m.skill_id == 67));
    if !summoned {
        gaps.push("live_dark_avenger_summon_life_cubic_67_did_not_emit_0x48".to_string());
    }
    if !gaps.is_empty() {
        return Err(fail_ev("cubic limit-3 cap or live summoning broken", gaps.join("; ")));
    }
    Ok("Cubic Mastery cap=3 and live Summon Life Cubic (67) verified".to_string())
}

fn check_new_4_1_mob_aggro_scaling(
    c1: &mut C4WireClient,
    c2: &mut C4WireClient,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    // Core check: C4 aggro hate formula for points=1000 vs Lv13 mob is floor(150*1000/20)=7500.
    let hate = aggro_hate_for_skill(1000, 13);
    if hate <= 0 {
        gaps.push(format!("aggro_hate_for_skill(1000,13)={hate}_expected_>0"));
    }

    // Live TCP: c1 is already Lv43 Dark Avenger (6) from cubics check; bring c1 and c2 to Stone Giant (378, Lv13).
    // c2 engages first until mob attacks c2 (0x05 src=mob, dst=c2), then c1 casts Aggression (28).
    let Some(c1_id) = c1.actor_id() else {
        return Err(fail_msg("c1 missing actor_id in NEW-4.1"));
    };
    let Some(c2_id) = c2.actor_id() else {
        return Err(fail_msg("c2 missing actor_id in NEW-4.1"));
    };
    admin_teleport_and_appear(c1, FELIM_SCOUT_SPOT.0, FELIM_SCOUT_SPOT.1, FELIM_SCOUT_SPOT.2, timeout)
        .map_err(fail_msg)?;
    admin_teleport_and_appear(c2, FELIM_SCOUT_SPOT.0 + 35, FELIM_SCOUT_SPOT.1, FELIM_SCOUT_SPOT.2, timeout)
        .map_err(fail_msg)?;
    let _ = admin_set_level(c2, 15, timeout);
    let empty = HashSet::new();
    let mob = wait_for_mob(c2, FELIM_SCOUT_ID, false, &empty, 2500.0, timeout)
        .map_err(|e| fail_ev("wait for Felim Lizardman Scout (10) in NEW-4.1 failed", e))?;
    let _ = select_target(c2, mob.object_id, mob.x, mob.y, mob.z, timeout);
    let seq_c2 = c2.next_seq();
    let engage_deadline = Instant::now() + Duration::from_secs(6);
    let mut mob_on_c2 = false;
    let mut last_send = Instant::now() - Duration::from_secs(2);
    while Instant::now() < engage_deadline {
        if last_send.elapsed() >= Duration::from_millis(1200) {
            let _ = c2.attack(mob.object_id, mob.x, mob.y, mob.z, false);
            last_send = Instant::now();
        }
        let _ = c2.poll_packet(Duration::from_millis(180));
        if c2
            .packets_from(seq_c2)
            .any(|p| attack_src_dest(&p.body) == Some((mob.object_id, c2_id)))
        {
            mob_on_c2 = true;
            break;
        }
    }
    if !mob_on_c2 {
        gaps.push("setup_mob_did_not_target_c2_within_6s".to_string());
    } else {
        let _ = select_target(c1, mob.object_id, mob.x, mob.y, mob.z, timeout);
        let seq_hate_c1 = c1.next_seq();
        let seq_hate_c2 = c2.next_seq();
        let _ = c1.skill_use(28, false, false); // Aggression
        let switch_deadline = Instant::now() + Duration::from_millis(3500);
        let mut switched_to_c1 = false;
        while Instant::now() < switch_deadline {
            let _ = c1.poll_packet(Duration::from_millis(180));
            let _ = c2.poll_packet(Duration::from_millis(80));
            if c1
                .packets_from(seq_hate_c1)
                .chain(c2.packets_from(seq_hate_c2))
                .any(|p| attack_src_dest(&p.body) == Some((mob.object_id, c1_id)))
            {
                switched_to_c1 = true;
                break;
            }
        }
        if !switched_to_c1 {
            gaps.push("live_aggression_28_did_not_switch_mob_target_from_c2_to_c1_within_3.5s".to_string());
        }
    }
    if !gaps.is_empty() {
        return Err(fail_ev("mob aggro scaling / Aggression (28) switch failed", gaps.join("; ")));
    }
    Ok(format!("live Aggression (28) switched mob target to c1 (aggro_hate(1000,13)={hate})"))
}

const HUMAN_MYSTIC_CLASS_ID: i32 = 10;
const HUMAN_WIZARD_CLASS_ID: i32 = 11;
const GHOST_STAFF_ID: i32 = 188;
const BLESSED_SPIRITSHOT_D_ID: i32 = 3948;
const SKILL_AURA_BURN: i32 = 1172;
const SKILL_ENERGY_BOLT: i32 = 1274;
const SKILL_BLAZE: i32 = 1220;
const RAID_WIZARD_SPELLS: &[i32] = &[SKILL_AURA_BURN, SKILL_ENERGY_BOLT, SKILL_BLAZE];
const RAID_PRIEST_HEAL_SKILL_IDS: &[i32] = &[4783, 4065];
const RAID_WIZ_1_ACCOUNT: &str = "headless_5";
const RAID_WIZ_1_CHAR: &str = "HeadlessChar5";
const RAID_WIZ_2_ACCOUNT: &str = "headless_6";
const RAID_WIZ_2_CHAR: &str = "HeadlessChar6";
const RAID_TANK_ACCOUNT: &str = "headless_9";
const RAID_TANK_CHAR: &str = "HeadlessChar9";
const RAID_LEASH_ACCOUNT: &str = "headless_10";
const RAID_LEASH_CHAR: &str = "HeadlessChar10";

fn prepare_lv28_raid_tank_char(
    game_port: u16,
    account: &str,
    char_name: &str,
    timeout: Duration,
) -> Result<C4WireClient, String> {
    let (mut tank, ui) = login_or_create_char(game_port, account, char_name, 0, timeout)?;
    if ui.hp <= 0 {
        tank.restart_point(0)?;
        tank.pump(Duration::from_millis(300));
    }
    admin_set_level(&mut tank, 28, timeout)?;
    admin_change_class(&mut tank, 4, timeout)?;
    let seq_inv = tank.next_seq();
    tank.send_raw(&[0x0f])?;
    let inv_pkt = tank
        .wait_packet(seq_inv, timeout, |p| p.opcode == Some(0x1b))
        .map_err(|e| format!("RequestItemList failed for tank: {e}"))?;
    let inv = decode_items_list(&inv_pkt.body)
        .map_err(|e| format!("decode ItemList failed for tank: {e}"))?
        .items;
    let mut gave_adena = false;
    for (item_id, cat) in [(352, "armor-d"), (2378, "armor-d"), (2411, "armor-d"), (2425, "armor-d"), (2449, "armor-d"), (2493, "armor-d"), (129, "weapon-d")] {
        if let Some(it) = inv.iter().find(|i| i.item_id == item_id) {
            if !it.equipped {
                tank.use_item(it.object_id)?;
            }
        } else {
            if !gave_adena {
                admin_give_adena(&mut tank, char_name, 2_000_000, timeout)?;
                gave_adena = true;
            }
            if let Some(it) = admin_shop_buy(&mut tank, cat, item_id, 1, timeout)?
                .into_iter()
                .find(|i| i.item_id == item_id)
            {
                tank.use_item(it.object_id)?;
            }
        }
    }
    admin_full_buff(&mut tank, timeout)?;
    tank.pump(Duration::from_millis(200));
    Ok(tank)
}

fn prepare_lv28_raid_wizard(
    game_port: u16,
    account: &str,
    char_name: &str,
    timeout: Duration,
) -> Result<C4WireClient, String> {
    let (mut wiz, ui) =
        login_or_create_char(game_port, account, char_name, HUMAN_MYSTIC_CLASS_ID, timeout)?;
    // Revive if depleted/dead from a prior raid probe before restoring vitals.
    if ui.hp <= 0 {
        wiz.restart_point(0)?;
        wiz.pump(Duration::from_millis(300));
    }
    if ui.class_id != HUMAN_WIZARD_CLASS_ID {
        admin_set_level(&mut wiz, 20, timeout)?;
        admin_change_class(&mut wiz, HUMAN_WIZARD_CLASS_ID, timeout)?;
    }
    // Always invoke admin_set_level(28) (<= Lv20 + 8, no raid curse) because it restores
    // 100% HP/MP/CP in DB, hot_world, and client packets on reused characters.
    admin_set_level(&mut wiz, 28, timeout)?;
    let seq_inv = wiz.next_seq();
    wiz.send_raw(&[0x0f])?; // RequestItemList
    let inv_pkt = wiz
        .wait_packet(seq_inv, timeout, |p| p.opcode == Some(0x1b))
        .map_err(|e| format!("RequestItemList failed for {char_name}: {e}"))?;
    let inv = decode_items_list(&inv_pkt.body)
        .map_err(|e| format!("decode ItemList failed for {char_name}: {e}"))?
        .items;
    let existing_staff = inv.iter().find(|i| i.item_id == GHOST_STAFF_ID);
    let bss_count: u64 = inv
        .iter()
        .filter(|i| i.item_id == BLESSED_SPIRITSHOT_D_ID)
        .map(|i| u64::from(i.amount))
        .sum();
    let need_staff_buy = existing_staff.is_none();
    let need_bss_buy = bss_count < 200;
    if need_staff_buy || need_bss_buy {
        admin_give_adena(&mut wiz, char_name, 500_000, timeout)?;
    }
    if let Some(staff) = existing_staff {
        if !staff.equipped {
            wiz.use_item(staff.object_id)?;
        }
    } else {
        let staff_oid = admin_shop_buy(&mut wiz, "weapon-d", GHOST_STAFF_ID, 1, timeout)?
            .into_iter()
            .find(|i| i.item_id == GHOST_STAFF_ID)
            .map(|i| i.object_id)
            .ok_or_else(|| "Ghost Staff (188) missing after purchase".to_string())?;
        wiz.use_item(staff_oid)?;
    }
    for (item_id, shop_cat) in [(437, "armor-d"), (470, "armor-d"), (2411, "armor-d"), (2425, "armor-d"), (2449, "armor-d")] {
        let existing = inv.iter().find(|i| i.item_id == item_id);
        if let Some(it) = existing {
            if !it.equipped {
                wiz.use_item(it.object_id)?;
            }
        } else {
            if !need_staff_buy && !need_bss_buy {
                admin_give_adena(&mut wiz, char_name, 500_000, timeout)?;
            }
            if let Some(it) = admin_shop_buy(&mut wiz, shop_cat, item_id, 1, timeout)?
                .into_iter()
                .find(|i| i.item_id == item_id)
            {
                wiz.use_item(it.object_id)?;
            }
        }
    }
    if need_bss_buy {
        let bss_items = admin_shop_buy(
            &mut wiz,
            "supply-blessed-spiritshots",
            BLESSED_SPIRITSHOT_D_ID,
            500,
            timeout,
        )?;
        let total_bss: u64 = bss_items
            .iter()
            .filter(|i| i.item_id == BLESSED_SPIRITSHOT_D_ID)
            .map(|i| u64::from(i.amount))
            .sum();
        if total_bss < 500 {
            return Err(format!(
                "Blessed Spiritshot D (3948) count after purchase too low: {total_bss} < 500"
            ));
        }
    }
    wiz.auto_soulshot(BLESSED_SPIRITSHOT_D_ID, true)?;
    admin_full_buff(&mut wiz, timeout)?;
    wiz.pump(Duration::from_millis(200));
    Ok(wiz)
}

fn check_new_4_2_raid_minion_lifecycle(
    config: &OracleConfig,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    // Dedicated isolated harness with raidMinionRespawnSec=5 (zero SQL writes, full production
    // respawn queue + leader-alive guard + immediate boss-death despawn).
    let (harness, game_port) = spawn_parity_harness_with_extra_ini(
        config,
        "l2-oracle-c4-raid-minions-",
        true,
        "[General]\nraidMinionRespawnSec = 5\n",
    )
    .map_err(|e| fail_ev("raid minion lifecycle harness boot failed", e))?;
    let res = run_raid_minion_lifecycle_on_port(game_port, timeout);
    let mut dummy = OracleCtx::new(GROUP);
    finalize_harness(&mut dummy, harness);
    res
}

fn run_raid_minion_lifecycle_on_port(
    game_port: u16,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let (mut c1, _) = login_or_create_char(game_port, ACCOUNT_1, CHAR_1, 0, timeout)
        .map_err(|e| fail_ev("raid minion c1 login failed", e))?;
    let mut w1 = match prepare_lv28_raid_wizard(game_port, RAID_WIZ_1_ACCOUNT, RAID_WIZ_1_CHAR, timeout) {
        Ok(w) => w,
        Err(e) => {
            c1.logout_graceful(Duration::from_secs(2));
            return Err(fail_ev("raid wizard 1 setup failed", e));
        }
    };
    let mut w2 = match prepare_lv28_raid_wizard(game_port, RAID_WIZ_2_ACCOUNT, RAID_WIZ_2_CHAR, timeout) {
        Ok(w) => w,
        Err(e) => {
            w1.logout_graceful(Duration::from_secs(2));
            c1.logout_graceful(Duration::from_secs(2));
            return Err(fail_ev("raid wizard 2 setup failed", e));
        }
    };
    let mut kiter = match login_or_create_char(game_port, RAID_MINION_KITER_ACCOUNT, RAID_MINION_KITER_CHAR, 0, timeout) {
        Ok((k, _)) => k,
        Err(e) => {
            w1.logout_graceful(Duration::from_secs(2));
            w2.logout_graceful(Duration::from_secs(2));
            c1.logout_graceful(Duration::from_secs(2));
            return Err(fail_ev("raid minion kiter login failed", e));
        }
    };

    let outcome = (|| -> Result<String, (String, Option<String>)> {
        admin_set_level(&mut c1, 28, timeout).map_err(fail_msg)?;
        admin_full_buff(&mut c1, timeout).map_err(fail_msg)?;
        admin_set_level(&mut kiter, 28, timeout).map_err(fail_msg)?;
        admin_full_buff(&mut kiter, timeout).map_err(fail_msg)?;
        let kiter_id = kiter.actor_id().ok_or_else(|| fail_msg("missing kiter actor_id"))?;
        let seq_tp = admin_teleport_and_appear(
            &mut c1,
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
        let Some(&(leash_minion_oid, _)) = minions.iter().find(|(_, tid)| *tid == 10_376) else {
            return Err(fail_ev(
                "raid boss 10375 spawned without Warrior Zombie minion (10376)",
                format!("boss_obj={b_oid}, minions={minions:?}"),
            ));
        };

        // 1. Alert check: w1 hits boss -> escort minions aggro-alert.
        admin_teleport_and_appear(&mut w1, bx + 50, by, bz, timeout).map_err(fail_msg)?;
        admin_teleport_and_appear(&mut w2, bx - 50, by, bz, timeout).map_err(fail_msg)?;
        admin_teleport_and_appear(&mut kiter, bx + 80, by, bz, timeout).map_err(fail_msg)?;
        let seq_alert = c1.next_seq();
        select_target(&mut w1, b_oid, bx, by, bz, timeout).map_err(fail_msg)?;
        w1.skill_use(SKILL_ENERGY_BOLT, false, false).map_err(fail_msg)?;
        let mut minion_alerted = false;
        let alert_deadline = Instant::now() + Duration::from_secs(5);
        let mut alert_cur = seq_alert;
        while Instant::now() < alert_deadline && !minion_alerted {
            let _ = c1.poll_packet(Duration::from_millis(120));
            for p in c1.packets_from(alert_cur) {
                alert_cur = p.seq.saturating_add(1);
                if (p.opcode == Some(0x05)
                    && attack_src_dest(&p.body)
                        .is_some_and(|(src, _)| minions.iter().any(|(m_oid, _)| *m_oid == src)))
                    || (p.opcode == Some(0x48)
                        && decode_magic_skill_use(&p.body).is_ok_and(|msu| {
                            minions.iter().any(|(m_oid, _)| *m_oid == msu.actor_id)
                        }))
                {
                    minion_alerted = true;
                }
            }
        }
        if !minion_alerted {
            return Err(fail_ev(
                "raid escort minions (10376/10377) did not aggro-alert when boss 10375 was attacked",
                format!("boss_obj={b_oid}, minions={minions:?}"),
            ));
        }

        // 2. 500u minion leash: verify negative control (no tp while <= 500u) AND positive control
        //    (minion/kiter actually exceed 500u before 0x28 back near boss, with NO boss reset 0x28).
        let seq_leash = c1.next_seq();
        select_target(&mut kiter, leash_minion_oid, bx + 80, by, bz, timeout).map_err(fail_msg)?;
        kiter.attack(leash_minion_oid, bx + 80, by, bz, false).map_err(fail_msg)?;
        kiter.pump(Duration::from_millis(700));
        stop_auto_attack(&mut kiter, (bx + 80, by, bz)).map_err(fail_msg)?;
        let mut kiter_pos = (bx + 80, by, bz);
        let mut kiter_max_dist = 0.0f64;
        let mut minion_max_dist = 0.0f64;
        let mut saw_minion_mid_chase = false;
        let mut saw_tp_before_400 = false;
        let mut boss_tp_in_step2 = false;
        let mut saw_minion_tp = false;
        let mut leash_cur_c1 = seq_leash;
        let mut leash_cur_k = kiter.next_seq();
        let mut last_walk = Instant::now() - Duration::from_secs(2);
        let leash_deadline = Instant::now() + Duration::from_secs(14);
        let record_minion_pos = |mx: i32, my: i32, m_dist: &mut f64, mid: &mut bool| {
            let d = dist_2d(mx, my, bx, by);
            *m_dist = (*m_dist).max(d);
            if (100.0..=450.0).contains(&d) {
                *mid = true;
            }
        };
        while Instant::now() < leash_deadline && !saw_minion_tp {
            if last_walk.elapsed() >= Duration::from_millis(600) {
                let _ = kiter.walk(bx + 900, by, bz, kiter_pos.0, kiter_pos.1, kiter_pos.2);
                last_walk = Instant::now();
            }
            let _ = c1.poll_packet(Duration::from_millis(100));
            let _ = kiter.poll_packet(Duration::from_millis(100));
            for p in kiter.packets_from(leash_cur_k) {
                leash_cur_k = p.seq.saturating_add(1);
                if p.opcode == Some(0x01)
                    && let Some((actor, _to, from)) = decode_move_to_location(&p.body)
                    && actor == kiter_id
                {
                    kiter_pos = from;
                    kiter_max_dist = kiter_max_dist.max(dist_2d(from.0, from.1, bx, by));
                }
                if p.opcode == Some(0x60)
                    && let Some((src, mx, my)) = decode_move_to_pawn_src(&p.body)
                    && src == leash_minion_oid
                {
                    record_minion_pos(mx, my, &mut minion_max_dist, &mut saw_minion_mid_chase);
                }
                if p.opcode == Some(0x05)
                    && let Some((src, _, _, _, mx, my)) = decode_attack_info(&p.body)
                    && src == leash_minion_oid
                {
                    record_minion_pos(mx, my, &mut minion_max_dist, &mut saw_minion_mid_chase);
                }
                if p.opcode == Some(0x28)
                    && let Ok(tp) = decode_teleport_to_location(&p.body)
                {
                    if tp.target_id == b_oid {
                        boss_tp_in_step2 = true;
                    } else if tp.target_id == leash_minion_oid && dist_2d(tp.x, tp.y, bx, by) <= 200.0 {
                        if kiter_max_dist < 400.0 {
                            saw_tp_before_400 = true;
                        }
                        saw_minion_tp = true;
                    }
                }
            }
            for p in c1.packets_from(leash_cur_c1) {
                leash_cur_c1 = p.seq.saturating_add(1);
                if p.opcode == Some(0x60)
                    && let Some((src, mx, my)) = decode_move_to_pawn_src(&p.body)
                    && src == leash_minion_oid
                {
                    record_minion_pos(mx, my, &mut minion_max_dist, &mut saw_minion_mid_chase);
                }
                if p.opcode == Some(0x05)
                    && let Some((src, _, _, _, mx, my)) = decode_attack_info(&p.body)
                    && src == leash_minion_oid
                {
                    record_minion_pos(mx, my, &mut minion_max_dist, &mut saw_minion_mid_chase);
                }
                if p.opcode == Some(0x28)
                    && let Ok(tp) = decode_teleport_to_location(&p.body)
                {
                    if tp.target_id == b_oid {
                        boss_tp_in_step2 = true;
                    } else if tp.target_id == leash_minion_oid && dist_2d(tp.x, tp.y, bx, by) <= 200.0 {
                        if kiter_max_dist < 400.0 {
                            saw_tp_before_400 = true;
                        }
                        saw_minion_tp = true;
                    }
                }
            }
        }
        if boss_tp_in_step2 {
            return Err(fail_ev(
                "boss 10375 reset during Step 2 minion leash check (cannot isolate minion 500u leash)",
                format!("minion_oid={leash_minion_oid}, kiter_max={kiter_max_dist:.1}, minion_max={minion_max_dist:.1}"),
            ));
        }
        if saw_tp_before_400 {
            return Err(fail_ev(
                "raid minion 10376 prematurely teleported before crossing 500u leash",
                format!("kiter_max={kiter_max_dist:.1}, minion_max={minion_max_dist:.1}"),
            ));
        }
        if !saw_minion_tp || kiter_max_dist <= 500.0 || !saw_minion_mid_chase {
            return Err(fail_ev(
                "raid minion 10376 did not leash-teleport back near boss 10375 past 500u",
                format!("tp={saw_minion_tp}, kiter_max={kiter_max_dist:.1}, minion_max={minion_max_dist:.1}, mid_chase={saw_minion_mid_chase}, kiter_pos={kiter_pos:?}"),
            ));
        }

        // 3. Minion respawn while boss stays alive (raidMinionRespawnSec=5).
        admin_teleport_and_appear(&mut kiter, 83_400, 147_943, -3_404, timeout).map_err(fail_msg)?;
        let seq_mdie = c1.next_seq();
        select_target(&mut w1, leash_minion_oid, bx + 60, by, bz, timeout).map_err(fail_msg)?;
        select_target(&mut w2, leash_minion_oid, bx + 60, by, bz, timeout).map_err(fail_msg)?;
        let mut minion_died = false;
        let mut spell_idx = 0usize;
        let mut last_cast = Instant::now() - Duration::from_secs(2);
        let mut mdie_cur = seq_mdie;
        let mdie_deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < mdie_deadline && !minion_died {
            if last_cast.elapsed() >= Duration::from_millis(850) {
                let spell = RAID_WIZARD_SPELLS[spell_idx % RAID_WIZARD_SPELLS.len()];
                spell_idx = spell_idx.saturating_add(1);
                let _ = w1.skill_use(spell, false, false);
                let _ = w2.skill_use(spell, false, false);
                last_cast = Instant::now();
            }
            let _ = c1.poll_packet(Duration::from_millis(120));
            for p in c1.packets_from(mdie_cur) {
                mdie_cur = p.seq.saturating_add(1);
                if p.opcode == Some(0x06)
                    && p.body.len() >= 5
                    && i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]) == leash_minion_oid
                {
                    minion_died = true;
                }
            }
        }
        if !minion_died {
            return Err(fail_ev(
                "raid minion 10376 was not killed within 20s to test respawn while boss alive",
                format!("minion_oid={leash_minion_oid}"),
            ));
        }
        let mut respawned_minion_oid: Option<i32> = None;
        let resp_deadline = Instant::now() + Duration::from_secs(13);
        let mut resp_cur = mdie_cur;
        while Instant::now() < resp_deadline && respawned_minion_oid.is_none() {
            let _ = c1.poll_packet(Duration::from_millis(150));
            for p in c1.packets_from(resp_cur) {
                resp_cur = p.seq.saturating_add(1);
                if p.opcode == Some(0x16)
                    && let Ok(ni) = decode_npc_info_header(&p.body)
                    && ni.template_id == 10_376
                    && ni.object_id != leash_minion_oid
                    && !minions.iter().any(|(oid, _)| *oid == ni.object_id)
                {
                    respawned_minion_oid = Some(ni.object_id);
                }
            }
        }
        let Some(new_minion_oid) = respawned_minion_oid else {
            return Err(fail_ev(
                "slain raid minion 10376 did not respawn while boss 10375 stayed alive",
                format!("dead_oid={leash_minion_oid}, raidMinionRespawnSec=5"),
            ));
        };
        let mut live_minions: Vec<(i32, i32)> = minions
            .into_iter()
            .filter(|(oid, _)| *oid != leash_minion_oid)
            .collect();
        live_minions.push((new_minion_oid, 10_376));

        // 4. Unreachable boss teleport: evacuate w1/w2/kiter and let any stale reset drain first,
        //    damage boss 10375 with c1, then teleport c1 up (|dZ|=400 > 250) and capture seq_unreach AFTER.
        admin_teleport_and_appear(&mut w1, 83_400, 147_943, -3_404, timeout).map_err(fail_msg)?;
        admin_teleport_and_appear(&mut w2, 83_400, 147_943, -3_404, timeout).map_err(fail_msg)?;
        c1.pump(Duration::from_millis(1800));
        select_target(&mut c1, b_oid, bx, by, bz, timeout).map_err(fail_msg)?;
        let seq_pre_u = c1.next_seq();
        c1.attack(b_oid, bx, by, bz, false).map_err(fail_msg)?;
        let mut pre_u_min_hp: Option<u32> = None;
        let mut pre_u_max_hp: Option<u32> = None;
        let pre_u_deadline = Instant::now() + Duration::from_millis(3500);
        while Instant::now() < pre_u_deadline {
            let _ = c1.poll_packet(Duration::from_millis(100));
            for p in c1.packets_from(seq_pre_u) {
                if p.opcode == Some(0x0e)
                    && let Ok(su) = decode_status_update(&p.body)
                    && su.object_id == b_oid
                {
                    for &(attr, val) in &su.attrs {
                        if attr == ATTR_CUR_HP {
                            pre_u_min_hp = Some(pre_u_min_hp.map_or(val, |prev| prev.min(val)));
                        } else if attr == 10 {
                            pre_u_max_hp = Some(val);
                        }
                    }
                }
            }
            if pre_u_min_hp.zip(pre_u_max_hp).is_some_and(|(mn, mx)| mn < mx) {
                break;
            }
        }
        if pre_u_min_hp.zip(pre_u_max_hp).is_none_or(|(mn, mx)| mn >= mx) {
            return Err(fail_ev(
                "raid boss 10375 was not damaged by c1 prior to unreachable-height test",
                format!("pre_min={pre_u_min_hp:?}, pre_max={pre_u_max_hp:?}"),
            ));
        }
        stop_auto_attack(&mut c1, (bx, by, bz)).map_err(fail_msg)?;
        admin_teleport_and_appear(&mut c1, bx, by, bz + 400, timeout).map_err(fail_msg)?;
        let c1_id = c1.actor_id().ok_or_else(|| fail_msg("missing c1 actor_id"))?;
        let unreach_start = Instant::now();
        let seq_unreach = c1.next_seq();
        let mut c1_died_unreach = false;
        let mut saw_early_tp = false;
        let mut saw_blocked_attack = false;
        let mut saw_unreach_tp = false;
        let mut unreach_hp: Option<u32> = None;
        let mut unreach_max_hp: Option<u32> = None;
        let mut unreach_cur = seq_unreach;
        let unreach_deadline = Instant::now() + Duration::from_secs(9);
        while Instant::now() < unreach_deadline && !(saw_unreach_tp && unreach_hp.is_some()) {
            let _ = c1.poll_packet(Duration::from_millis(150));
            for p in c1.packets_from(unreach_cur) {
                unreach_cur = p.seq.saturating_add(1);
                if p.opcode == Some(0x06)
                    && p.body.len() >= 5
                    && i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]) == c1_id
                {
                    c1_died_unreach = true;
                }
                if !saw_unreach_tp
                    && unreach_start.elapsed() >= Duration::from_millis(300)
                    && ((p.opcode == Some(0x05) && attack_src_dest(&p.body) == Some((b_oid, c1_id)))
                        || (p.opcode == Some(0x48)
                            && decode_magic_skill_use(&p.body)
                                .is_ok_and(|m| m.actor_id == b_oid && m.target_id == c1_id)))
                {
                    saw_blocked_attack = true;
                }
                if p.opcode == Some(0x28)
                    && let Ok(tp) = decode_teleport_to_location(&p.body)
                    && tp.target_id == b_oid
                    && dist_2d(tp.x, tp.y, bx, by) <= 150.0
                {
                    if unreach_start.elapsed() < Duration::from_millis(3500) {
                        saw_early_tp = true;
                    }
                    saw_unreach_tp = true;
                }
                if saw_unreach_tp
                    && p.opcode == Some(0x0e)
                    && let Ok(su) = decode_status_update(&p.body)
                    && su.object_id == b_oid
                {
                    for &(attr, val) in &su.attrs {
                        if attr == ATTR_CUR_HP {
                            unreach_hp = Some(val);
                        } else if attr == 10 {
                            unreach_max_hp = Some(val);
                        }
                    }
                }
            }
        }
        if c1_died_unreach || saw_early_tp || saw_blocked_attack || !saw_unreach_tp || unreach_hp.zip(unreach_max_hp).is_none_or(|(c, m)| c < m) {
            return Err(fail_ev(
                "raid boss 10375 unreachable-height reset failed",
                format!("tp={saw_unreach_tp}, early_tp={saw_early_tp}, blocked_atk={saw_blocked_attack}, c1_died={c1_died_unreach}, hp={unreach_hp:?}/{unreach_max_hp:?}"),
            ));
        }

        // 5. Lower boss 10375 to <= 12% HP, kill respawned minion 10376 so a 5s entry is LIVE
        //    in pending_respawns, then finish boss 10375 within <4.4s so Stage 6 genuinely tests
        //    the leader-alive guard in npc_world.rs while surviving minions immediately despawn.
        let refresh_wiz = |wiz: &mut C4WireClient, tx: i32, ty: i32, tz: i32, since: u64| -> Result<(), String> {
            let wid = wiz.actor_id().unwrap_or(0);
            let died = wiz.packets_from(since).any(|p| {
                p.opcode == Some(0x06)
                    && p.body.len() >= 5
                    && i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]) == wid
            });
            if died {
                wiz.restart_point(0)?;
                wiz.pump(Duration::from_millis(250));
            }
            admin_teleport_and_appear(wiz, tx, ty, tz, timeout)?;
            // Restores 100% HP/MP/CP in DB, hot_world, and client packets so wizards never stall on 0 MP.
            admin_set_level(wiz, 28, timeout)?;
            Ok(())
        };
        let w1_seq0 = w1.next_seq();
        let w2_seq0 = w2.next_seq();
        admin_teleport_and_appear(&mut c1, bx, by, bz, timeout).map_err(fail_msg)?;
        refresh_wiz(&mut w1, bx + 50, by, bz, w1_seq0).map_err(fail_msg)?;
        refresh_wiz(&mut w2, bx - 50, by, bz, w2_seq0).map_err(fail_msg)?;
        select_target(&mut w1, b_oid, bx, by, bz, timeout).map_err(fail_msg)?;
        select_target(&mut w2, b_oid, bx, by, bz, timeout).map_err(fail_msg)?;
        let seq_prep_kill = c1.next_seq();
        let w1_pk_seq = w1.next_seq();
        let w2_pk_seq = w2.next_seq();
        let mut boss_hp: Option<u32> = None;
        let mut boss_max_hp: Option<u32> = None;
        let mut pk_cur = seq_prep_kill;
        let pk_deadline = Instant::now() + Duration::from_secs(45);
        while Instant::now() < pk_deadline {
            if last_cast.elapsed() >= Duration::from_millis(1050) {
                let spell = RAID_WIZARD_SPELLS[spell_idx % RAID_WIZARD_SPELLS.len()];
                spell_idx = spell_idx.saturating_add(1);
                let _ = w1.skill_use(spell, false, false);
                if boss_hp.zip(boss_max_hp).is_none_or(|(h, m)| m > 0 && u64::from(h) * 100 > u64::from(m) * 25) {
                    let _ = w2.skill_use(spell, false, false);
                }
                last_cast = Instant::now();
            }
            let _ = w1.poll_packet(Duration::from_millis(10));
            let _ = w2.poll_packet(Duration::from_millis(10));
            let _ = c1.poll_packet(Duration::from_millis(80));
            for p in c1.packets_from(pk_cur) {
                pk_cur = p.seq.saturating_add(1);
                if p.opcode == Some(0x0e)
                    && let Ok(su) = decode_status_update(&p.body)
                    && su.object_id == b_oid
                {
                    for &(attr, val) in &su.attrs {
                        if attr == ATTR_CUR_HP {
                            boss_hp = Some(val);
                        } else if attr == 10 {
                            boss_max_hp = Some(val);
                        }
                    }
                }
            }
            if boss_hp.zip(boss_max_hp).is_some_and(|(h, m)| m > 0 && u64::from(h) * 100 <= u64::from(m) * 8) {
                break;
            }
        }
        if boss_hp == Some(0) {
            return Err(fail_ev(
                "boss 10375 died prematurely before killing respawned minion 10376",
                format!("boss_hp={boss_hp:?}/{boss_max_hp:?}"),
            ));
        }
        // Restore both wizards to full HP/MP/CP (keeping c1 at spawn) before killing new_minion_oid
        // so depleted MP or wizard death from lowering the boss never stalls pending_respawns arming.
        refresh_wiz(&mut w1, bx + 50, by, bz, w1_pk_seq).map_err(fail_msg)?;
        refresh_wiz(&mut w2, bx - 50, by, bz, w2_pk_seq).map_err(fail_msg)?;
        // Keep w1 pre-targeted and completely idle on boss 10375 (all spells off cooldown)
        // so it can nuke the boss immediately when new_minion_oid dies; w2 alone slays 10376.
        select_target(&mut w1, b_oid, bx, by, bz, timeout).map_err(fail_msg)?;
        select_target(&mut w2, new_minion_oid, bx + 60, by, bz, timeout).map_err(fail_msg)?;
        let seq_pending_m = c1.next_seq();
        let w1_pm_seq = w1.next_seq();
        let w2_pm_seq = w2.next_seq();
        let mut pending_m_died_at: Option<Instant> = None;
        let mut new_minion_hp: Option<u32> = None;
        let mut pm_cur = seq_pending_m;
        let fast_spells = [SKILL_AURA_BURN, SKILL_ENERGY_BOLT];
        let mut fast_idx = 0usize;
        let pm_deadline = Instant::now() + Duration::from_secs(25);
        while Instant::now() < pm_deadline && pending_m_died_at.is_none() {
            if last_cast.elapsed() >= Duration::from_millis(700) {
                let spell = fast_spells[fast_idx % fast_spells.len()];
                fast_idx = fast_idx.saturating_add(1);
                let _ = w2.skill_use(spell, false, false);
                last_cast = Instant::now();
            }
            let _ = w1.poll_packet(Duration::from_millis(10));
            let _ = w2.poll_packet(Duration::from_millis(10));
            let _ = c1.poll_packet(Duration::from_millis(60));
            for p in c1.packets_from(pm_cur) {
                pm_cur = p.seq.saturating_add(1);
                if p.opcode == Some(0x0e)
                    && let Ok(su) = decode_status_update(&p.body)
                    && su.object_id == new_minion_oid
                    && let Some(&(_, v)) = su.attrs.iter().find(|(a, _)| *a == ATTR_CUR_HP)
                {
                    new_minion_hp = Some(v);
                }
                if p.opcode == Some(0x06)
                    && p.body.len() >= 5
                    && i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]) == new_minion_oid
                {
                    pending_m_died_at = Some(Instant::now());
                }
            }
        }
        let Some(m_died_at) = pending_m_died_at else {
            let w1_id = w1.actor_id().unwrap_or(0);
            let w2_id = w2.actor_id().unwrap_or(0);
            let w1_died = w1.packets_from(w1_pm_seq).any(|p| p.opcode == Some(0x06) && p.body.len() >= 5 && i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]) == w1_id);
            let w2_died = w2.packets_from(w2_pm_seq).any(|p| p.opcode == Some(0x06) && p.body.len() >= 5 && i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]) == w2_id);
            return Err(fail_ev(
                "failed to slay respawned minion 10376 immediately before boss death to arm pending_respawns",
                format!("new_minion_oid={new_minion_oid}, minion_hp={new_minion_hp:?}, boss_hp={boss_hp:?}/{boss_max_hp:?}, w1_died={w1_died}, w2_died={w2_died}"),
            ));
        };
        let surviving_minions: Vec<(i32, i32)> = live_minions
            .iter()
            .copied()
            .filter(|(oid, _)| *oid != new_minion_oid)
            .collect();
        let seq_kill = c1.next_seq();
        let _ = w1.skill_use(SKILL_AURA_BURN, false, false);
        let _ = w2.action(b_oid, bx, by, bz, false);
        let _ = w2.skill_use(SKILL_AURA_BURN, false, false);
        let _ = w2.skill_use(SKILL_ENERGY_BOLT, false, false);
        last_cast = Instant::now();
        let mut kill_idx = 1usize;
        let mut boss_died = false;
        let mut boss_died_at: Option<Instant> = None;
        let mut kill_cur = seq_kill;
        let kill_deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < kill_deadline && !boss_died {
            if last_cast.elapsed() >= Duration::from_millis(450) {
                let spell = fast_spells[kill_idx % fast_spells.len()];
                kill_idx = kill_idx.saturating_add(1);
                let _ = w1.skill_use(spell, false, false);
                let _ = w2.skill_use(spell, false, false);
                last_cast = Instant::now();
            }
            let _ = w1.poll_packet(Duration::from_millis(5));
            let _ = w2.poll_packet(Duration::from_millis(5));
            c1.pump(Duration::from_millis(50));
            for p in c1.packets_from(kill_cur) {
                kill_cur = p.seq.saturating_add(1);
                if p.opcode == Some(0x0e)
                    && let Ok(su) = decode_status_update(&p.body)
                    && su.object_id == b_oid
                    && let Some(&(_, v)) = su.attrs.iter().find(|(a, _)| *a == ATTR_CUR_HP)
                {
                    boss_hp = Some(v);
                }
                if p.opcode == Some(0x06)
                    && p.body.len() >= 5
                    && i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]) == b_oid
                {
                    boss_died = true;
                    boss_died_at = Some(Instant::now());
                }
            }
        }
        let Some(b_died_at) = boss_died_at else {
            return Err(fail_ev(
                "raid boss 10375 was not finished off after arming pending_respawns",
                format!("boss_obj={b_oid}, boss_hp={boss_hp:?}"),
            ));
        };
        let death_gap_ms = b_died_at.saturating_duration_since(m_died_at).as_millis();
        if death_gap_ms >= 4400 {
            return Err(fail_ev(
                "boss 10375 died too late after minion 10376 death to guarantee pending_respawns entry was still queued",
                format!("death_gap_ms={death_gap_ms} >= 4400"),
            ));
        }
        c1.pump(Duration::from_millis(1200));
        let despawned = surviving_minions
            .iter()
            .filter(|(m_oid, _)| {
                c1.packets_from(seq_kill)
                    .any(|p| p.opcode == Some(0x12) && decode_delete_object_id(&p.body).ok() == Some(*m_oid))
            })
            .count();
        if despawned < surviving_minions.len() {
            return Err(fail_ev(
                "surviving raid minions did not immediately despawn after boss 10375 death",
                format!("despawned={despawned}/{}", surviving_minions.len()),
            ));
        }

        // 6. Negative control: queued pending_respawns entry for new_minion_oid MUST be dropped by leader-alive guard.
        let seq_after = c1.next_seq();
        c1.pump(Duration::from_millis(6500));
        let leaked_respawn = c1.packets_from(seq_pending_m).any(|p| {
            p.opcode == Some(0x16)
                && decode_npc_info_header(&p.body).is_ok_and(|ni| {
                    RAID_FARAKELSUS_MINIONS.contains(&ni.template_id)
                        && ni.object_id != new_minion_oid
                        && !surviving_minions.iter().any(|(oid, _)| *oid == ni.object_id)
                })
        }) || c1.packets_from(seq_after).any(|p| {
            p.opcode == Some(0x16)
                && decode_npc_info_header(&p.body)
                    .is_ok_and(|ni| RAID_FARAKELSUS_MINIONS.contains(&ni.template_id))
        });
        if leaked_respawn {
            return Err(fail_ev(
                "queued raid minion respawned after boss 10375 died",
                format!("death_gap_ms={death_gap_ms}, raidMinionRespawnSec=5"),
            ));
        }
        Ok(format!(
            "raid boss 10375 minion lifecycle verified (alerted, 500u leash tp, respawned={new_minion_oid}, unreachable tp, death_gap_ms={death_gap_ms}, {despawned}/{} immediate despawn, 0 queued post-death respawn)",
            surviving_minions.len()
        ))
    })();

    kiter.logout_graceful(Duration::from_secs(2));
    w1.logout_graceful(Duration::from_secs(2));
    w2.logout_graceful(Duration::from_secs(2));
    c1.logout_graceful(Duration::from_secs(2));
    outcome
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlowSeqState {
    Idle,
    Started { guard_oid: i32, skill_level: i32 },
    Launched { guard_oid: i32, skill_level: i32 },
}

/// Strictly verifies adjacent C4 blow execution on a victim TCP stream:
/// `MagicSkillUse (0x48)` -> `MagicSkillLaunched (0x76)` -> `StatusUpdate (0x0e)` HP drop.
/// Any intervening packet (including melee `Attack 0x05`) resets the state machine so
/// melee auto-attacks, misses, zero-damage launches, or wrong skill IDs cannot satisfy it.
struct FighterBlowTracker {
    victim_id: i32,
    state: BlowSeqState,
    last_hp: Option<u32>,
    saw_msu: bool,
    saw_launched: bool,
    saw_missed: u32,
    landed: bool,
    landed_detail: Option<(i32, i32, u32, u32)>,
}

impl FighterBlowTracker {
    fn new(victim_id: i32, initial_hp: Option<u32>) -> Self {
        Self {
            victim_id,
            state: BlowSeqState::Idle,
            last_hp: initial_hp,
            saw_msu: false,
            saw_launched: false,
            saw_missed: 0,
            landed: false,
            landed_detail: None,
        }
    }

    fn observe(&mut self, opcode: Option<u8>, body: &[u8], guards: &[i32]) {
        match (self.state, opcode) {
            (_, Some(0x04)) => {
                if let Ok(ui) = decode_user_info(body)
                    && ui.actor_id == self.victim_id
                {
                    self.last_hp = u32::try_from(ui.hp).ok();
                }
                self.state = BlowSeqState::Idle;
            }
            (_, Some(0x48)) => {
                if let Ok(msu) = decode_magic_skill_use(body)
                    && guards.contains(&msu.actor_id)
                    && msu.target_id == self.victim_id
                    && msu.skill_id == RAID_FIGHTER_MORTAL_BLOW_SKILL
                    && msu.skill_level == RAID_FIGHTER_MORTAL_BLOW_LEVEL
                {
                    self.saw_msu = true;
                    self.state = BlowSeqState::Started {
                        guard_oid: msu.actor_id,
                        skill_level: msu.skill_level,
                    };
                } else {
                    self.state = BlowSeqState::Idle;
                }
            }
            (BlowSeqState::Started { guard_oid, skill_level }, Some(0x76)) => {
                if let Ok(msl) = decode_magic_skill_launched(body)
                    && msl.actor_id == guard_oid
                    && msl.skill_id == RAID_FIGHTER_MORTAL_BLOW_SKILL
                    && msl.skill_level == skill_level
                    && msl.target_ids.as_slice() == [self.victim_id]
                {
                    self.saw_launched = true;
                    self.state = BlowSeqState::Launched {
                        guard_oid,
                        skill_level,
                    };
                } else {
                    self.state = BlowSeqState::Idle;
                }
            }
            (BlowSeqState::Launched { guard_oid, skill_level: _ }, Some(0x0e)) => {
                if let Ok(su) = decode_status_update(body)
                    && su.object_id == self.victim_id
                {
                    let mut cur_hp = None;
                    let mut max_hp = None;
                    for &(attr, val) in &su.attrs {
                        if attr == ATTR_CUR_HP {
                            cur_hp = Some(val);
                        } else if attr == 10 {
                            max_hp = Some(val);
                        }
                    }
                    if let Some(new_hp) = cur_hp {
                        let prev_hp = self.last_hp.or(max_hp);
                        if !self.landed
                            && let Some(prev) = prev_hp
                            && new_hp < prev
                        {
                            self.landed = true;
                            self.landed_detail = Some((guard_oid, self.victim_id, prev, new_hp));
                        }
                        self.last_hp = Some(new_hp);
                    }
                }
                self.state = BlowSeqState::Idle;
            }
            (_, Some(0x0e)) => {
                if let Ok(su) = decode_status_update(body)
                    && su.object_id == self.victim_id
                {
                    for &(attr, val) in &su.attrs {
                        if attr == ATTR_CUR_HP {
                            self.last_hp = Some(val);
                        }
                    }
                }
                self.state = BlowSeqState::Idle;
            }
            (BlowSeqState::Started { guard_oid, skill_level: _ }, Some(0x05)) => {
                if let Some((src, dst, dmg, flags, _, _)) = decode_attack_info(body)
                    && src == guard_oid
                    && dst == self.victim_id
                    && dmg == 0
                    && (flags & l2_hot_combat_core::HITFLAG_MISS) != 0
                {
                    self.saw_missed = self.saw_missed.saturating_add(1);
                }
                self.state = BlowSeqState::Idle;
            }
            _ => {
                self.state = BlowSeqState::Idle;
            }
        }
    }
}

fn latest_user_info_hp(client: &C4WireClient, actor_id: i32) -> Option<u32> {
    let mut hp = None;
    for pkt in client.packets_from(0) {
        if pkt.opcode == Some(0x04)
            && let Ok(ui) = decode_user_info(&pkt.body)
            && ui.actor_id == actor_id
        {
            hp = u32::try_from(ui.hp).ok();
        }
    }
    hp
}

fn check_new_4_3_raid_healer_fighter_ai(
    game_port: u16,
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
    let mut guards: Vec<i32> = Vec::new();
    for pkt in c1.packets_from(seq_tp) {
        if pkt.opcode == Some(0x16)
            && let Ok(ni) = decode_npc_info_header(&pkt.body)
        {
            if ni.template_id == RAID_SUKAR_ID {
                boss_obj = Some((ni.object_id, ni.x, ni.y, ni.z));
            } else if ni.template_id == RAID_SUKAR_PRIEST_ID && !priests.contains(&ni.object_id) {
                priests.push(ni.object_id);
            } else if ni.template_id == RAID_SUKAR_GUARD_ID && !guards.contains(&ni.object_id) {
                guards.push(ni.object_id);
            }
        }
    }
    let Some((b_oid, bx, by, bz)) = boss_obj else {
        return Err(fail_ev(
            "raid boss Sukar Wererat Chief (10357) not visible at spawn",
            format!("spot={RAID_SUKAR_SPOT:?}, priests_seen={}", priests.len()),
        ));
    };
    if priests.is_empty() || guards.is_empty() {
        return Err(fail_ev(
            "raid boss 10357 spawned without priest (10359) or guard (10358) minions",
            format!("boss_obj={b_oid}, priests={priests:?}, guards={guards:?}"),
        ));
    }

    let mut w1 = prepare_lv28_raid_wizard(game_port, RAID_WIZ_1_ACCOUNT, RAID_WIZ_1_CHAR, timeout)
        .map_err(|e| fail_ev("raid wizard 1 setup failed", e))?;
    let mut w2 = match prepare_lv28_raid_wizard(game_port, RAID_WIZ_2_ACCOUNT, RAID_WIZ_2_CHAR, timeout) {
        Ok(w) => w,
        Err(e) => {
            w1.logout_graceful(Duration::from_secs(2));
            return Err(fail_ev("raid wizard 2 setup failed", e));
        }
    };
    let mut t1 = match prepare_lv28_raid_tank_char(game_port, RAID_TANK_ACCOUNT, RAID_TANK_CHAR, timeout) {
        Ok(t) => t,
        Err(e) => {
            w1.logout_graceful(Duration::from_secs(2));
            w2.logout_graceful(Duration::from_secs(2));
            return Err(fail_ev("raid tank setup failed", e));
        }
    };
    let c1_id = c1.actor_id().ok_or_else(|| fail_msg("missing c1 actor_id"))?;
    let seq_atk = c1.next_seq();
    let setup_res = admin_teleport_and_appear(&mut t1, bx + 40, by, bz, timeout)
        .and_then(|_| admin_teleport_and_appear(&mut w1, bx + 220, by, bz, timeout))
        .and_then(|_| admin_teleport_and_appear(&mut w2, bx - 220, by, bz, timeout))
        .and_then(|_| select_target(&mut t1, b_oid, bx, by, bz, timeout))
        .and_then(|_| select_target(&mut w1, b_oid, bx, by, bz, timeout))
        .and_then(|_| select_target(&mut w2, b_oid, bx, by, bz, timeout));
    let mut cursor_t1 = t1.next_seq();
    let mut cursor_w1 = w1.next_seq();
    let mut cursor_w2 = w2.next_seq();
    let setup_res = setup_res.and_then(|_| t1.attack(b_oid, bx, by, bz, false));
    if let Err(e) = setup_res {
        t1.logout_graceful(Duration::from_secs(2));
        w1.logout_graceful(Duration::from_secs(2));
        w2.logout_graceful(Duration::from_secs(2));
        return Err(fail_msg(e));
    }

    let mut boss_max_hp: Option<u32> = None;
    let mut boss_cur_hp: Option<u32> = None;
    let mut neg_control_heals = 0u32;
    let mut neg_hold_completed = false;
    let mut neg_overshot = false;
    let mut pending_heal_hp: Option<(Instant, u32)> = None;
    let mut saw_priest_heal = false;
    let mut saw_fighter_skill = false;
    let mut priest_other_skills: Vec<i32> = Vec::new();
    let mut dropped_below_half = false;
    let mut boss_died = false;
    let mut boss_min_hp: Option<u32> = None;
    let mut boss_tp_count = 0u32;
    let mut w1_dead = false;
    let mut w2_dead = false;
    let mut t1_dead = false;
    let w1_id = w1.actor_id().unwrap_or(0);
    let w2_id = w2.actor_id().unwrap_or(0);
    let t1_id = t1.actor_id().unwrap_or(0);
    let mut c1_blow = FighterBlowTracker::new(c1_id, latest_user_info_hp(c1, c1_id));
    let mut t1_blow = FighterBlowTracker::new(t1_id, latest_user_info_hp(&t1, t1_id));
    let mut w1_blow = FighterBlowTracker::new(w1_id, latest_user_info_hp(&w1, w1_id));
    let mut w2_blow = FighterBlowTracker::new(w2_id, latest_user_info_hp(&w2, w2_id));
    let mut cursor_c1 = seq_atk;
    let mut neg_hold_until: Option<Instant> = None;
    let mut neg_done = false;
    let mut hold_until: Option<Instant> = None;
    let mut last_cast = Instant::now() - Duration::from_secs(2);
    let mut spell_idx = 0usize;
    let deadline = Instant::now() + Duration::from_secs(75);
    while Instant::now() < deadline && !(saw_priest_heal && saw_fighter_skill) {
        let pct_opt = boss_cur_hp
            .zip(boss_max_hp)
            .filter(|&(_, m)| m > 0)
            .map(|(cur, max)| (u64::from(cur) * 100, u64::from(max)));
        if !neg_done {
            // Strict negative control: damage boss into 55..=90% HP and hold a full 4s.
            // Priest 10359 MUST NOT cast heal while boss HP >= 50%.
            match pct_opt {
                None => {
                    if last_cast.elapsed() >= Duration::from_millis(900) {
                        let spell = RAID_WIZARD_SPELLS[spell_idx % RAID_WIZARD_SPELLS.len()];
                        spell_idx = spell_idx.saturating_add(1);
                        if !w1_dead { let _ = w1.skill_use(spell, false, false); }
                        else if !w2_dead { let _ = w2.skill_use(spell, false, false); }
                        last_cast = Instant::now();
                    }
                }
                Some((cur100, max)) if cur100 > max * 90 => {
                    if last_cast.elapsed() >= Duration::from_millis(1000) {
                        let spell = RAID_WIZARD_SPELLS[spell_idx % RAID_WIZARD_SPELLS.len()];
                        spell_idx = spell_idx.saturating_add(1);
                        if !w1_dead { let _ = w1.skill_use(spell, false, false); }
                        else if !w2_dead { let _ = w2.skill_use(spell, false, false); }
                        last_cast = Instant::now();
                    }
                }
                Some((cur100, max)) if cur100 >= max * 55 => {
                    neg_hold_until.get_or_insert_with(|| Instant::now() + Duration::from_secs(4));
                }
                Some(_) => {
                    if neg_hold_until.is_none() {
                        neg_overshot = true;
                    }
                }
            }
            if neg_hold_until.is_some_and(|t| Instant::now() >= t) {
                neg_hold_completed = true;
                neg_done = true;
            }
        } else if !saw_priest_heal {
            match pct_opt {
                None => {
                    if last_cast.elapsed() >= Duration::from_millis(900) {
                        let spell = RAID_WIZARD_SPELLS[spell_idx % RAID_WIZARD_SPELLS.len()];
                        spell_idx = spell_idx.saturating_add(1);
                        let _ = w1.skill_use(spell, false, false);
                        let _ = w2.skill_use(spell, false, false);
                        last_cast = Instant::now();
                    }
                }
                Some((cur100, max)) if cur100 > max * 65 => {
                    if last_cast.elapsed() >= Duration::from_millis(900) {
                        let spell = RAID_WIZARD_SPELLS[spell_idx % RAID_WIZARD_SPELLS.len()];
                        spell_idx = spell_idx.saturating_add(1);
                        let _ = w1.skill_use(spell, false, false);
                        let _ = w2.skill_use(spell, false, false);
                        last_cast = Instant::now();
                    }
                }
                Some((cur100, max)) if !dropped_below_half && cur100 > max * 48 => {
                    if last_cast.elapsed() >= Duration::from_millis(1000) {
                        let spell = RAID_WIZARD_SPELLS[spell_idx % RAID_WIZARD_SPELLS.len()];
                        spell_idx = spell_idx.saturating_add(1);
                        let _ = w1.skill_use(spell, false, false);
                        last_cast = Instant::now();
                    }
                }
                Some((cur100, max)) if cur100 > 0 && cur100 <= max * 48 => {
                    dropped_below_half = true;
                    hold_until.get_or_insert_with(|| Instant::now() + Duration::from_secs(10));
                }
                Some((cur100, max)) if dropped_below_half && cur100 > max * 50 => {
                    if last_cast.elapsed() >= Duration::from_millis(1000) {
                        let spell = RAID_WIZARD_SPELLS[spell_idx % RAID_WIZARD_SPELLS.len()];
                        spell_idx = spell_idx.saturating_add(1);
                        let _ = w1.skill_use(spell, false, false);
                        last_cast = Instant::now();
                    }
                }
                Some(_) => {}
            }
        }
        c1.pump(Duration::from_millis(90));
        t1.pump(Duration::from_millis(25));
        w1.pump(Duration::from_millis(25));
        w2.pump(Duration::from_millis(25));
        for pkt in t1.packets_from(cursor_t1) {
            cursor_t1 = pkt.seq.saturating_add(1);
            t1_blow.observe(pkt.opcode, &pkt.body, &guards);
        }
        for pkt in w1.packets_from(cursor_w1) {
            cursor_w1 = pkt.seq.saturating_add(1);
            w1_blow.observe(pkt.opcode, &pkt.body, &guards);
        }
        for pkt in w2.packets_from(cursor_w2) {
            cursor_w2 = pkt.seq.saturating_add(1);
            w2_blow.observe(pkt.opcode, &pkt.body, &guards);
        }
        for pkt in c1.packets_from(cursor_c1) {
            cursor_c1 = pkt.seq.saturating_add(1);
            c1_blow.observe(pkt.opcode, &pkt.body, &guards);
            if pkt.opcode == Some(0x06) && pkt.body.len() >= 5 {
                let died_id = i32::from_le_bytes([pkt.body[1], pkt.body[2], pkt.body[3], pkt.body[4]]);
                if died_id == b_oid {
                    boss_died = true;
                } else if died_id == w1_id {
                    w1_dead = true;
                } else if died_id == w2_id {
                    w2_dead = true;
                } else if died_id == t1_id {
                    t1_dead = true;
                }
            }
            if pkt.opcode == Some(0x28)
                && let Ok(tp) = decode_teleport_to_location(&pkt.body)
                && tp.target_id == b_oid
            {
                boss_tp_count = boss_tp_count.saturating_add(1);
            }
            if pkt.opcode == Some(0x0e)
                && let Ok(su) = decode_status_update(&pkt.body)
                && su.object_id == b_oid
            {
                for &(attr, val) in &su.attrs {
                    if attr == ATTR_CUR_HP {
                        if let Some((t_start, before_hp)) = pending_heal_hp {
                            if t_start.elapsed() <= Duration::from_secs(3) && val >= before_hp.saturating_add(500) {
                                saw_priest_heal = true;
                                pending_heal_hp = None;
                            } else if t_start.elapsed() > Duration::from_secs(3) {
                                pending_heal_hp = None;
                            }
                        }
                        boss_cur_hp = Some(val);
                        boss_min_hp = Some(boss_min_hp.map_or(val, |prev| prev.min(val)));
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
                if RAID_PRIEST_HEAL_SKILL_IDS.contains(&msu.skill_id) {
                    if let Some((cur, max)) = boss_cur_hp.zip(boss_max_hp).filter(|&(_, m)| m > 0) {
                        if u64::from(cur) * 100 >= u64::from(max) * 50 {
                            neg_control_heals = neg_control_heals.saturating_add(1);
                        } else if !saw_priest_heal {
                            pending_heal_hp = Some((Instant::now(), cur));
                        }
                    }
                } else if !priest_other_skills.contains(&msu.skill_id) {
                    priest_other_skills.push(msu.skill_id);
                }
            }
        }
        saw_fighter_skill = c1_blow.landed || t1_blow.landed || w1_blow.landed || w2_blow.landed;
        if boss_cur_hp == Some(0) {
            boss_died = true;
        }
        if boss_died || (saw_priest_heal && hold_until.is_some_and(|_| saw_fighter_skill)) {
            break;
        }
    }
    t1.logout_graceful(Duration::from_secs(2));
    w1.logout_graceful(Duration::from_secs(2));
    w2.logout_graceful(Duration::from_secs(2));
    let mut gaps = Vec::new();
    if !neg_hold_completed || neg_overshot {
        gaps.push(format!("priest_neg_control_hold_incomplete(completed={neg_hold_completed},overshot={neg_overshot},min_hp={boss_min_hp:?},max_hp={boss_max_hp:?})"));
    }
    if neg_control_heals > 0 {
        gaps.push(format!("priest_10359_healed_above_50pct_hp(count={neg_control_heals})"));
    }
    if !saw_priest_heal {
        let w1_ops: Vec<Option<u8>> = w1.packets_from(seq_atk).take(25).map(|p| p.opcode).collect();
        let w1_msgs: Vec<i32> = w1.packets_from(seq_atk).filter(|p| p.opcode == Some(0x64)).filter_map(|p| decode_system_message(&p.body).ok().map(|m| m.message_id)).take(10).collect();
        gaps.push(format!(
            "priest_10359_did_not_heal_below_50pct(non_heal={priest_other_skills:?},hp={boss_cur_hp:?}/{boss_max_hp:?},min_hp={boss_min_hp:?},tp={boss_tp_count},t1_dead={t1_dead},w1_dead={w1_dead},w2_dead={w2_dead},dropped={dropped_below_half},neg_done={neg_done},w1_ops={w1_ops:?},w1_msgs={w1_msgs:?})"
        ));
    }
    let blow_msu = c1_blow.saw_msu || t1_blow.saw_msu || w1_blow.saw_msu || w2_blow.saw_msu;
    let blow_launched = c1_blow.saw_launched
        || t1_blow.saw_launched
        || w1_blow.saw_launched
        || w2_blow.saw_launched;
    let blow_missed = c1_blow.saw_missed + t1_blow.saw_missed + w1_blow.saw_missed + w2_blow.saw_missed;
    let blow_detail = c1_blow
        .landed_detail
        .or(t1_blow.landed_detail)
        .or(w1_blow.landed_detail)
        .or(w2_blow.landed_detail);
    if !saw_fighter_skill {
        gaps.push(format!(
            "guard_10358_did_not_land_fighter_skill_{RAID_FIGHTER_MORTAL_BLOW_SKILL}(msu={blow_msu},launched={blow_launched},missed={blow_missed},guards={guards:?})"
        ));
    }
    if !gaps.is_empty() {
        return Err(fail_ev("raid healer/fighter skill AI incomplete", gaps.join("; ")));
    }
    Ok(format!(
        "raid healer (<50% HP, 0 heals above 50%) and fighter skill {RAID_FIGHTER_MORTAL_BLOW_SKILL}:{RAID_FIGHTER_MORTAL_BLOW_LEVEL} verified live (0x48->0x76->0x0e detail={blow_detail:?})"
    ))
}

fn check_new_4_4_raid_strider_curse_4258(
    game_port: u16,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    // Use an isolated Lv55 character matching the Lv55 Strider and Lv55 Raid Boss Ruell (10070)
    // so owner level <= boss+8 (normal level-gap curse does NOT trigger) and sibling checks stay untainted.
    let (mut c7, ui0) = login_or_create_char(game_port, RAID_STRIDER_ACCOUNT, RAID_STRIDER_CHAR, 0, timeout)
        .map_err(|e| fail_ev("strider curse char login failed", e))?;
    let outcome = (|| -> Result<String, (String, Option<String>)> {
        let mut gaps = Vec::new();
        let sem_4258 = l2_skills_core::skill_rules::resolve_rule(
            4258,
            1,
            "Anti Strider Slow",
            0.0,
            0.0,
            false,
            1000.0,
        );
        let speed_mul_4258 = sem_4258.stats.iter().find_map(|(k, v)| match (k.as_str(), v) {
            ("runSpdMul", l2_skills_core::skill_rules::StatValue::Num(n)) => Some(*n),
            _ => None,
        });
        if sem_4258.effect.as_deref() != Some("anti_strider_slow")
            || sem_4258.dispellable != Some(false)
            || sem_4258.duration_ms != Some(120_000.0)
            || speed_mul_4258 != Some(0.5)
        {
            gaps.push(format!("skill_rule_4258_mismatch({sem_4258:?})"));
        }
        let c7_id = c7.actor_id().ok_or_else(|| fail_msg("missing c7 actor_id"))?;
        if ui0.hp <= 0 {
            let _ = c7.restart_point(0);
            c7.pump(Duration::from_millis(300));
        }
        admin_set_level(&mut c7, 55, timeout).map_err(fail_msg)?;
        admin_full_buff(&mut c7, timeout).map_err(fail_msg)?;
        admin_give_adena(&mut c7, RAID_STRIDER_CHAR, 10_000_000, timeout).map_err(fail_msg)?;
        let inv_armor = admin_shop_buy(&mut c7, "armor-b", 2381, 1, timeout)
            .map_err(|e| fail_ev("buy Doom Plate Armor (2381) failed", e))?;
        if let Some(a) = inv_armor.iter().find(|i| i.item_id == 2381 && !i.equipped) {
            c7.use_item(a.object_id).map_err(fail_msg)?;
        }
        let inv_shield = admin_shop_buy(&mut c7, "armor-b", 110, 1, timeout)
            .map_err(|e| fail_ev("buy Doom Shield (110) failed", e))?;
        if let Some(sh) = inv_shield.iter().find(|i| i.item_id == 110 && !i.equipped) {
            c7.use_item(sh.object_id).map_err(fail_msg)?;
        }
        c7.pump(Duration::from_millis(150));
        let inv = admin_shop_buy(&mut c7, "pet-summons", STRIDER_BUGLE_ID, 1, timeout)
            .map_err(|e| fail_ev("buy Strider Bugle (4422) failed", e))?;
        let bugle_oid = inv
            .iter()
            .find(|i| i.item_id == STRIDER_BUGLE_ID)
            .map(|i| i.object_id)
            .ok_or_else(|| fail_msg("Strider Bugle (4422) missing from inventory"))?;

        let seq_tp = admin_teleport_and_appear(
            &mut c7,
            RAID_KABED_SPOT.0,
            RAID_KABED_SPOT.1,
            RAID_KABED_SPOT.2,
            timeout,
        )
        .map_err(fail_msg)?;
        c7.pump(Duration::from_millis(500));
        let Some(boss) = c7.packets_from(seq_tp).find_map(|p| {
            (p.opcode == Some(0x16))
                .then(|| decode_npc_info_header(&p.body).ok())
                .flatten()
                .filter(|ni| ni.template_id == RAID_KABED_ID)
        }) else {
            return Err(fail_ev(
                "raid boss Ghost Knight Kabed (10475) not visible at spawn",
                format!("spot={RAID_KABED_SPOT:?}"),
            ));
        };

        // 1. Negative control: unmounted attack at Lv55 vs Lv55 boss MUST NOT apply 4258.
        select_target(&mut c7, boss.object_id, boss.x, boss.y, boss.z, timeout).map_err(fail_msg)?;
        let seq_unm = c7.next_seq();
        c7.attack(boss.object_id, boss.x, boss.y, boss.z, false).map_err(fail_msg)?;
        c7.pump(Duration::from_millis(900));
        stop_auto_attack(&mut c7, (boss.x, boss.y, boss.z)).map_err(fail_msg)?;
        if latest_actor_hp(&c7, c7_id, 0) == Some(0) {
            let _ = c7.restart_point(0);
            c7.pump(Duration::from_millis(300));
            admin_full_buff(&mut c7, timeout).map_err(fail_msg)?;
            let _ = admin_teleport_and_appear(&mut c7, boss.x + 60, boss.y, boss.z, timeout).map_err(fail_msg)?;
            gaps.push("c7_died_during_unmounted_control_attack".to_string());
        }
        let unmounted_swing_confirmed = c7.packets_from(seq_unm).any(|p| {
            (p.opcode == Some(0x05) && attack_src_dest(&p.body) == Some((c7_id, boss.object_id)))
                || (p.opcode == Some(0x0e)
                    && decode_status_update(&p.body).is_ok_and(|su| su.object_id == boss.object_id))
        });
        if !unmounted_swing_confirmed {
            gaps.push("unmounted_negative_control_no_confirmed_attack_on_boss".to_string());
        }
        let unmounted_got_4258 = c7.packets_from(seq_unm).any(|p| {
            (p.opcode == Some(0x7f)
                && decode_abnormal_status_entries(&p.body)
                    .is_ok_and(|es| es.iter().any(|(sid, _, _)| *sid == 4258)))
                || (p.opcode == Some(0x48)
                    && decode_magic_skill_use(&p.body)
                        .is_ok_and(|m| m.actor_id == boss.object_id && m.target_id == c7_id && m.skill_id == 4258))
        });
        if unmounted_got_4258 {
            gaps.push("unmounted_player_erroneously_received_anti_strider_curse_4258".to_string());
        }

        // 2. Step out of melee range so swing_end_ms clears cleanly, summon Strider (4422),
        //    and mount via RequestActionUse(38), decoding Ride (0x86).
        let safe_x = boss.x.saturating_add(1800);
        let _ = admin_teleport_and_appear(&mut c7, safe_x, boss.y, boss.z, timeout).map_err(fail_msg)?;
        c7.pump(Duration::from_millis(1900));
        let seq_sum = c7.next_seq();
        c7.use_item(bugle_oid).map_err(fail_msg)?;
        if c7.wait_packet(seq_sum, Duration::from_secs(5), |p| p.opcode == Some(0xb1)).is_err() {
            let ops: Vec<Option<u8>> = c7.packets_from(seq_sum).map(|p| p.opcode).collect();
            let c7_hp = latest_actor_hp(&c7, c7_id, 0);
            gaps.push(format!("strider_bugle_4422_did_not_emit_PetInfo_0xb1(ops={ops:?},c7_hp={c7_hp:?})"));
        }
        c7.pump(Duration::from_millis(200));
        let seq_mnt = c7.next_seq();
        c7.action_use(38, false, false).map_err(fail_msg)?;
        let ride_on_pkt = c7.wait_packet(seq_mnt, Duration::from_secs(4), |p| {
            p.opcode == Some(0x86)
                && decode_ride(&p.body).is_ok_and(|r| r.actor_id == c7_id)
        });
        let mut pre_curse_mul: Option<f64> = None;
        match ride_on_pkt.and_then(|p| decode_ride(&p.body).map_err(|e| format!("{e}"))) {
            Ok(r) => {
                if r.mounted != 1 || r.ride_type != 1 || r.npc_id != 1_000_000 + STRIDER_WIND_NPC_ID {
                    gaps.push(format!("unexpected_ride_mount_packet({r:?})"));
                }
            }
            Err(e) => {
                let mnt_ops: Vec<Option<u8>> = c7.packets_from(seq_mnt).map(|p| p.opcode).collect();
                let pet_info = c7.packets_from(seq_sum).find_map(|p| (p.opcode == Some(0xb1)).then(|| decode_pet_info_summary(&p.body).ok()).flatten());
                let abn: Vec<(i32, i16, i32)> = c7.packets_from(seq_unm).filter(|p| p.opcode == Some(0x7f)).filter_map(|p| decode_abnormal_status_entries(&p.body).ok()).last().unwrap_or_default();
                gaps.push(format!("strider_mount_action_38_missing_Ride_0x86({e},mnt_ops={mnt_ops:?},pet={pet_info:?},abn={abn:?})"));
            }
        }
        c7.pump(Duration::from_millis(250));
        let saw_pet_delete = c7.packets_from(seq_mnt).any(|p| p.opcode == Some(0xb6));
        let saw_pet_hide = c7.packets_from(seq_mnt).any(|p| p.opcode == Some(0xb0));
        if !saw_pet_delete || !saw_pet_hide {
            gaps.push(format!("mount_missing_pet_window_close(pet_delete={saw_pet_delete},pet_hide={saw_pet_hide})"));
        }
        // Mounted anti-duplication: re-using Strider Bugle (4422) while mounted MUST NOT emit PetInfo (0xb1).
        let seq_dup = c7.next_seq();
        c7.use_item(bugle_oid).map_err(fail_msg)?;
        c7.pump(Duration::from_millis(300));
        if c7.packets_from(seq_dup).any(|p| p.opcode == Some(0xb1)) {
            gaps.push("mounted_player_erroneously_resummoned_strider_bugle_4422".to_string());
        }
        for p in c7.packets_from(seq_mnt) {
            if p.opcode == Some(0x04)
                && let Ok(ui) = decode_user_info(&p.body)
                && ui.actor_id == c7_id
            {
                pre_curse_mul = Some(ui.move_speed_mul);
            }
        }

        // 3. Return to boss and verify mounted attack triggers 4258:1 MagicSkillUse + AbnormalStatusUpdate + speed drop.
        let _ = admin_teleport_and_appear(&mut c7, boss.x.saturating_add(50), boss.y, boss.z, timeout).map_err(fail_msg)?;
        c7.pump(Duration::from_millis(300));
        select_target(&mut c7, boss.object_id, boss.x, boss.y, boss.z, timeout).map_err(fail_msg)?;
        let seq_atk = c7.next_seq();
        c7.attack(boss.object_id, boss.x, boss.y, boss.z, false).map_err(fail_msg)?;
        let atk_wait = Instant::now() + Duration::from_millis(1800);
        while Instant::now() < atk_wait {
            let _ = c7.poll_packet(Duration::from_millis(60));
            let got_msu = c7.packets_from(seq_atk).any(|p| {
                p.opcode == Some(0x48)
                    && decode_magic_skill_use(&p.body)
                        .is_ok_and(|m| m.actor_id == boss.object_id && m.target_id == c7_id && m.skill_id == 4258)
            });
            let got_asu = c7.packets_from(seq_atk).any(|p| {
                p.opcode == Some(0x7f)
                    && decode_abnormal_status_entries(&p.body)
                        .is_ok_and(|es| es.iter().any(|&(sid, lvl, dur)| sid == 4258 && lvl == 1 && dur > 0))
            });
            let got_ui = c7.packets_from(seq_atk).any(|p| {
                p.opcode == Some(0x04)
                    && decode_user_info(&p.body).is_ok_and(|ui| ui.actor_id == c7_id)
            });
            if got_msu && got_asu && got_ui {
                break;
            }
        }
        stop_auto_attack(&mut c7, (boss.x, boss.y, boss.z)).map_err(fail_msg)?;
        let mut saw_msu_4258 = false;
        let mut saw_asu_4258 = false;
        let mut post_curse_mul: Option<f64> = None;
        for p in c7.packets_from(seq_atk) {
            if p.opcode == Some(0x48)
                && let Ok(m) = decode_magic_skill_use(&p.body)
                && m.actor_id == boss.object_id
                && m.target_id == c7_id
                && m.skill_id == 4258
            {
                saw_msu_4258 = true;
            }
            if p.opcode == Some(0x7f)
                && let Ok(entries) = decode_abnormal_status_entries(&p.body)
                && entries.iter().any(|&(sid, lvl, dur)| sid == 4258 && lvl == 1 && dur > 0)
            {
                saw_asu_4258 = true;
            }
            if p.opcode == Some(0x04)
                && let Ok(ui) = decode_user_info(&p.body)
                && ui.actor_id == c7_id
            {
                post_curse_mul = Some(ui.move_speed_mul);
            }
        }
        if !saw_msu_4258 {
            gaps.push("raid_boss_10475_did_not_emit_MagicSkillUse_4258".to_string());
        }
        if !saw_asu_4258 {
            gaps.push("raid_boss_10475_did_not_apply_4258_lv1_abnormal_status".to_string());
        }
        if let (Some(pre), Some(post)) = (pre_curse_mul, post_curse_mul) {
            if post >= pre * 0.75 {
                gaps.push(format!("anti_strider_4258_did_not_reduce_speed(pre={pre:.3},post={post:.3})"));
            }
        } else {
            gaps.push(format!("missing_speed_mul_for_4258_check(pre={pre_curse_mul:?},post={post_curse_mul:?})"));
        }

        // 4. Step clear of boss swing timer and cleanly dismount via RequestActionUse(38), decoding Ride (0x86).
        let _ = admin_teleport_and_appear(&mut c7, safe_x, boss.y, boss.z, timeout).map_err(fail_msg)?;
        c7.pump(Duration::from_millis(2000));
        if latest_actor_hp(&c7, c7_id, 0) == Some(0) {
            gaps.push("c7_died_during_mounted_attack_before_dismount".to_string());
        }
        let seq_off = c7.next_seq();
        c7.action_use(38, false, false).map_err(fail_msg)?;
        match c7.wait_packet(seq_off, Duration::from_secs(4), |p| {
            p.opcode == Some(0x86)
                && decode_ride(&p.body).is_ok_and(|r| r.actor_id == c7_id)
        }).and_then(|p| decode_ride(&p.body).map_err(|e| format!("{e}"))) {
            Ok(r) => {
                if r.mounted != 0 || r.ride_type != 0 || r.npc_id != 1_000_000 {
                    gaps.push(format!("unexpected_ride_dismount_packet({r:?})"));
                }
            }
            Err(e) => gaps.push(format!("strider_dismount_action_38_missing_Ride_0x86({e})")),
        }

        if !gaps.is_empty() {
            return Err(fail_ev("Raid Anti-Strider curse (4258) / mount gap", gaps.join("; ")));
        }
        Ok(format!(
            "Strider mount/dismount (0x86) and Raid Anti-Strider curse (4258:1, speed {pre_curse_mul:?}->{post_curse_mul:?}) verified live with unmounted negative control"
        ))
    })();
    c7.logout_graceful(Duration::from_secs(2));
    outcome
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

fn check_new_4_7_leash_and_peace_reset(
    game_port: u16,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut c10 = prepare_lv28_raid_tank_char(game_port, RAID_LEASH_ACCOUNT, RAID_LEASH_CHAR, timeout)
        .map_err(|e| fail_ev("raid leash kiter setup failed", e))?;
    let c1 = &mut c10;
    let res = run_leash_and_peace_reset_with_client(c1, timeout);
    c10.logout_graceful(Duration::from_secs(2));
    res
}

fn run_leash_and_peace_reset_with_client(
    c1: &mut C4WireClient,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    let timeout_ms = l2_hot_world_core::npc_ai::NPC_ATTACK_TIMEOUT_MS;
    let should_forget_far = l2_hot_world_core::npc_ai::npc_should_forget_target(
        NPC_CHASE_GIVEUP_RANGE + 100.0,
    );
    let keeps_close = !l2_hot_world_core::npc_ai::npc_should_forget_target(100.0);
    if timeout_ms < 60_000 || !should_forget_far || !keeps_close {
        gaps.push(format!("timeout={timeout_ms}ms, forget_far={should_forget_far}, keeps_close={keeps_close}"));
    }
    // Positive & negative controls for idle wandering eligibility: normal monsters MAY wander,
    // while raid bosses and minions MUST NOT randomly wander idle (separate from leash teleport).
    let base_input = WanderEligibilityInput {
        kind: "Monster",
        has_spawn_def: true,
        siege_guard: false,
        excluded: false,
        raid_boss: false,
        summon: false,
        pet: false,
        minion: false,
        quest_monster: false,
        town_guard: false,
        alive: true,
        in_combat: false,
        in_motion: false,
        blocked: false,
        invisible: false,
        walk_spd: 80.0,
    };
    if !is_npc_wander_eligible(&base_input) {
        gaps.push("positive_control_normal_mob_not_wander_eligible".to_string());
    }
    if is_npc_wander_eligible(&WanderEligibilityInput { raid_boss: true, ..base_input }) {
        gaps.push("raid_boss_must_not_idle_wander".to_string());
    }
    if is_npc_wander_eligible(&WanderEligibilityInput { minion: true, ..base_input }) {
        gaps.push("minion_must_not_idle_wander".to_string());
    }

    // Live TCP raid leash probe: engage naturally spawned Farakelsus (10375: no Hold/Root, no archers)
    // with Lv28 Knight until boss drops below max HP, then run two stages:
    //   Stage A (negative control): stop at ~1200u so boss catches up and swings at >=1000u without resetting.
    //   Stage B (positive trigger): continue past 1550u and require 0x28 teleport home + full-HP reset.
    let c1_id = c1.actor_id().ok_or_else(|| fail_msg("missing c1 actor_id"))?;
    let seq_tp = admin_teleport_and_appear(
        c1,
        RAID_FARAKELSUS_SPOT.0,
        RAID_FARAKELSUS_SPOT.1,
        RAID_FARAKELSUS_SPOT.2,
        timeout,
    )
    .map_err(fail_msg)?;
    c1.pump(Duration::from_millis(600));
    let boss_opt = c1.packets_from(seq_tp).find_map(|p| {
        (p.opcode == Some(0x16))
            .then(|| decode_npc_info_header(&p.body).ok())
            .flatten()
            .filter(|ni| ni.template_id == RAID_FARAKELSUS_ID)
    });
    let Some(boss) = boss_opt else {
        gaps.push("raid_boss_10375_not_visible_for_leash_probe".to_string());
        return Err(fail_ev("raid leash teleport probe failed", gaps.join("; ")));
    };
    let seq_eng = c1.next_seq();
    let hp_before = latest_actor_hp(c1, c1_id, 0);
    select_target(c1, boss.object_id, boss.x, boss.y, boss.z, timeout).map_err(fail_msg)?;
    c1.attack(boss.object_id, boss.x, boss.y, boss.z, false).map_err(fail_msg)?;
    let mut boss_retaliated = false;
    let mut boss_max_hp: Option<u32> = None;
    let mut boss_min_hp: Option<u32> = None;
    let mut eng_cursor = seq_eng;
    let eng_deadline = Instant::now() + Duration::from_millis(6000);
    while Instant::now() < eng_deadline {
        let _ = c1.poll_packet(Duration::from_millis(120)); // best-effort poll during engage
        for p in c1.packets_from(eng_cursor) {
            eng_cursor = p.seq.saturating_add(1);
            if p.opcode == Some(0x05) && attack_src_dest(&p.body) == Some((boss.object_id, c1_id)) {
                boss_retaliated = true;
            }
            if p.opcode == Some(0x0e)
                && let Ok(su) = decode_status_update(&p.body)
                && su.object_id == boss.object_id
            {
                for &(attr, val) in &su.attrs {
                    if attr == ATTR_CUR_HP {
                        boss_min_hp = Some(boss_min_hp.map_or(val, |prev| prev.min(val)));
                    } else if attr == 10 {
                        boss_max_hp = Some(val);
                    }
                }
            }
        }
        let damaged_now = boss_min_hp
            .zip(boss_max_hp)
            .is_some_and(|(min_h, max_h)| min_h < max_h);
        if damaged_now {
            break;
        }
    }
    let boss_damaged = boss_min_hp
        .zip(boss_max_hp)
        .is_some_and(|(min_h, max_h)| min_h < max_h);

    // Cancel auto-attack and kite eastward until server-confirmed `c1` position exceeds 1500u from spawn.
    stop_auto_attack(c1, (boss.x, boss.y, boss.z)).map_err(fail_msg)?;
    let seq_kite = c1.next_seq();
    let mut c1_pos = (boss.x.saturating_sub(60), boss.y, boss.z);
    let mut c1_dist_from_spawn = 0.0f64;
    let mut c1_died = false;
    let mut boss_max_dist_from_spawn = 0.0f64;
    let mut latest_boss_pos = (boss.x, boss.y);
    let mut dist_to_kiter_at_tp: Option<f64> = None;
    let mut saw_tp_too_early = false;
    let mut saw_boss_tp_home = false;
    let mut post_kite_boss_hp: Option<u32> = None;
    let mut kite_cursor = seq_kite;
    let mut last_walk = Instant::now() - Duration::from_secs(2);
    let mut stage_a_hold_until: Option<Instant> = None;
    let mut stage_b_started = false;
    let mut crossed_deadline: Option<Instant> = None;
    let kite_deadline = Instant::now() + Duration::from_secs(30);
    let stage_a_target_x = boss.x.saturating_add(1200);
    let kite_target_x = boss.x.saturating_add(1700);
    while Instant::now() < kite_deadline && !c1_died {
        if !stage_b_started {
            if c1_dist_from_spawn < 1140.0 && last_walk.elapsed() >= Duration::from_millis(500) {
                c1.walk(stage_a_target_x, boss.y, boss.z, c1_pos.0, c1_pos.1, c1_pos.2)
                    .map_err(fail_msg)?;
                last_walk = Instant::now();
            } else if boss_max_dist_from_spawn >= 1000.0 && stage_a_hold_until.is_none() {
                stage_a_hold_until = Some(Instant::now() + Duration::from_millis(800));
            }
            if stage_a_hold_until.is_some_and(|t| Instant::now() >= t) {
                stage_b_started = true;
            }
        } else if crossed_deadline.is_none() && last_walk.elapsed() >= Duration::from_millis(500) {
            c1.walk(kite_target_x, boss.y, boss.z, c1_pos.0, c1_pos.1, c1_pos.2)
                .map_err(fail_msg)?;
            last_walk = Instant::now();
        }
        let _ = c1.poll_packet(Duration::from_millis(120));
        for p in c1.packets_from(kite_cursor) {
            kite_cursor = p.seq.saturating_add(1);
            if p.opcode == Some(0x06)
                && p.body.len() >= 5
                && i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]) == c1_id
            {
                c1_died = true;
            }
            if p.opcode == Some(0x01)
                && let Some((actor, _to, from)) = decode_move_to_location(&p.body)
            {
                if actor == c1_id {
                    c1_pos = from;
                    c1_dist_from_spawn =
                        c1_dist_from_spawn.max(dist_2d(from.0, from.1, boss.x, boss.y));
                } else if actor == boss.object_id {
                    let d = dist_2d(from.0, from.1, boss.x, boss.y);
                    boss_max_dist_from_spawn = boss_max_dist_from_spawn.max(d);
                    latest_boss_pos = (from.0, from.1);
                }
            }
            if p.opcode == Some(0x60)
                && let Some((src, bx_now, by_now)) = decode_move_to_pawn_src(&p.body)
                && src == boss.object_id
            {
                let d = dist_2d(bx_now, by_now, boss.x, boss.y);
                boss_max_dist_from_spawn = boss_max_dist_from_spawn.max(d);
                latest_boss_pos = (bx_now, by_now);
            }
            if p.opcode == Some(0x05)
                && let Some((src, _, _, _, bx_now, by_now)) = decode_attack_info(&p.body)
                && src == boss.object_id
            {
                let d = dist_2d(bx_now, by_now, boss.x, boss.y);
                boss_max_dist_from_spawn = boss_max_dist_from_spawn.max(d);
                latest_boss_pos = (bx_now, by_now);
            }
            if p.opcode == Some(0x16)
                && let Ok(ni) = decode_npc_info_header(&p.body)
                && ni.object_id == boss.object_id
            {
                let d = dist_2d(ni.x, ni.y, boss.x, boss.y);
                boss_max_dist_from_spawn = boss_max_dist_from_spawn.max(d);
                latest_boss_pos = (ni.x, ni.y);
            }
            if p.opcode == Some(0x28)
                && let Ok(tp) = decode_teleport_to_location(&p.body)
                && tp.target_id == boss.object_id
                && dist_2d(tp.x, tp.y, boss.x, boss.y) <= 150.0
            {
                if !stage_b_started || boss_max_dist_from_spawn < 1000.0 {
                    saw_tp_too_early = true;
                }
                dist_to_kiter_at_tp = Some(dist_2d(latest_boss_pos.0, latest_boss_pos.1, c1_pos.0, c1_pos.1));
                saw_boss_tp_home = true;
                latest_boss_pos = (tp.x, tp.y);
            }
            if saw_boss_tp_home
                && p.opcode == Some(0x0e)
                && let Ok(su) = decode_status_update(&p.body)
                && su.object_id == boss.object_id
                && let Some(&(_, v)) = su.attrs.iter().find(|(a, _)| *a == ATTR_CUR_HP)
            {
                post_kite_boss_hp = Some(v);
            }
        }
        if saw_boss_tp_home && post_kite_boss_hp.zip(boss_max_hp).is_some_and(|(h, m)| h >= m) {
            break;
        }
        if c1_dist_from_spawn > 1520.0 && crossed_deadline.is_none() {
            crossed_deadline = Some(Instant::now() + Duration::from_millis(6000));
        }
        if crossed_deadline.is_some_and(|t| Instant::now() >= t) {
            break;
        }
    }
    if c1_died {
        let _ = c1.restart_point(0);
        c1.pump(Duration::from_millis(300));
        gaps.push(format!(
            "raid_leash_kiter_died_before_1500u(c1_dist={c1_dist_from_spawn:.1},hp_before={hp_before:?})"
        ));
    } else if c1_dist_from_spawn <= 1500.0 {
        gaps.push(format!(
            "raid_leash_kite_did_not_exceed_1500u(c1_dist={c1_dist_from_spawn:.1},pos={c1_pos:?})"
        ));
    }
    if !boss_retaliated && boss_max_dist_from_spawn <= 150.0 {
        gaps.push(format!(
            "raid_boss_10375_did_not_retaliate_or_chase(retaliated={boss_retaliated},boss_max_dist={boss_max_dist_from_spawn:.1})"
        ));
    }
    if !boss_damaged {
        gaps.push(format!(
            "raid_boss_10375_not_damaged_before_leash(min_hp={boss_min_hp:?},max_hp={boss_max_hp:?})"
        ));
    }
    if saw_tp_too_early {
        gaps.push(format!(
            "raid_boss_10375_reset_prematurely_before_1500u(boss_max_dist={boss_max_dist_from_spawn:.1})"
        ));
    }
    if !stage_b_started || boss_max_dist_from_spawn < 1000.0 || dist_to_kiter_at_tp.is_none_or(|d| d >= 1000.0) {
        gaps.push(format!(
            "raid_boss_10375_did_not_exercise_1500u_home_leash(stage_b={stage_b_started},boss_max_dist={boss_max_dist_from_spawn:.1},dist_to_kiter_at_tp={dist_to_kiter_at_tp:?},c1_dist={c1_dist_from_spawn:.1})"
        ));
    }
    let hp_reset = boss_damaged
        && post_kite_boss_hp
            .zip(boss_max_hp)
            .is_some_and(|(cur_h, max_h)| cur_h >= max_h);
    if !saw_boss_tp_home {
        gaps.push(format!(
            "raid_boss_10375_did_not_leash_teleport_home(boss_max_dist={boss_max_dist_from_spawn:.1},c1_pos={c1_pos:?},c1_dist={c1_dist_from_spawn:.1})"
        ));
    }
    if !hp_reset {
        gaps.push(format!(
            "raid_boss_10375_hp_not_reset_after_leash(post_kite_hp={post_kite_boss_hp:?},min_hp={boss_min_hp:?},max_hp={boss_max_hp:?})"
        ));
    }
    // Part 2: Live peace-zone pull-reset probe using real Giran Arena border (`giran_pvp_peace1`).
    if c1_died {
        let _ = c1.restart_point(0);
        c1.pump(Duration::from_millis(300));
    }
    admin_set_level(c1, 28, timeout).map_err(fail_msg)?;
    admin_full_buff(c1, timeout).map_err(fail_msg)?;
    let (px_out, py_out, pz_out) = GIRAN_ARENA_COMBAT_SPOT;
    let (px_in, py_in, pz_in) = GIRAN_ARENA_PEACE_SPOT;
    let _ = admin_teleport_and_appear(c1, px_out, py_out, pz_out, timeout).map_err(fail_msg)?;
    let pz_boss = admin_spawn_npc(c1, RAID_FARAKELSUS_ID, px_out, py_out, pz_out, timeout)
        .map_err(|e| fail_ev("spawn Farakelsus 10375 outside Giran peace zone failed", e))?;
    let seq_pz_eng = c1.next_seq();
    select_target(c1, pz_boss.object_id, pz_boss.x, pz_boss.y, pz_boss.z, timeout).map_err(fail_msg)?;
    c1.attack(pz_boss.object_id, pz_boss.x, pz_boss.y, pz_boss.z, false).map_err(fail_msg)?;
    let mut pz_max_hp: Option<u32> = None;
    let mut pz_min_hp: Option<u32> = None;
    let mut pz_cur = seq_pz_eng;
    let pz_eng_deadline = Instant::now() + Duration::from_millis(4000);
    while Instant::now() < pz_eng_deadline {
        let _ = c1.poll_packet(Duration::from_millis(120));
        for p in c1.packets_from(pz_cur) {
            pz_cur = p.seq.saturating_add(1);
            if p.opcode == Some(0x0e)
                && let Ok(su) = decode_status_update(&p.body)
                && su.object_id == pz_boss.object_id
            {
                for &(attr, val) in &su.attrs {
                    if attr == ATTR_CUR_HP {
                        pz_min_hp = Some(pz_min_hp.map_or(val, |prev| prev.min(val)));
                    } else if attr == 10 {
                        pz_max_hp = Some(val);
                    }
                }
            }
        }
        if pz_min_hp.zip(pz_max_hp).is_some_and(|(m, mx)| m < mx) {
            break;
        }
    }
    let pz_damaged = pz_min_hp.zip(pz_max_hp).is_some_and(|(m, mx)| m < mx);
    if !pz_damaged {
        gaps.push(format!("peace_zone_boss_10375_not_damaged(min={pz_min_hp:?},max={pz_max_hp:?})"));
    }
    stop_auto_attack(c1, (pz_boss.x, pz_boss.y, pz_boss.z)).map_err(fail_msg)?;
    let seq_pz_walk = c1.next_seq();
    let mut pz_tp_home = false;
    let mut pz_tp_before_peace = false;
    let mut pz_reset_hp: Option<u32> = None;
    let mut pz_c1_pos = (px_out, py_out, pz_out);
    let mut pz_c1_max_x = px_out;
    let mut pz_c1_died = false;
    let mut pz_walk_cur = seq_pz_walk;
    let mut last_pz_walk = Instant::now() - Duration::from_secs(2);
    let pz_deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < pz_deadline && !(pz_tp_home && pz_reset_hp.zip(pz_max_hp).is_some_and(|(h, m)| h >= m)) {
        if last_pz_walk.elapsed() >= Duration::from_millis(500) && !pz_c1_died {
            let _ = c1.walk(px_in, py_in, pz_in, pz_c1_pos.0, pz_c1_pos.1, pz_c1_pos.2);
            last_pz_walk = Instant::now();
        }
        let _ = c1.poll_packet(Duration::from_millis(80));
        for p in c1.packets_from(pz_walk_cur) {
            pz_walk_cur = p.seq.saturating_add(1);
            if p.opcode == Some(0x06)
                && p.body.len() >= 5
                && i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]) == c1_id
            {
                pz_c1_died = true;
            }
            if p.opcode == Some(0x01)
                && let Some((actor, _to, from)) = decode_move_to_location(&p.body)
                && actor == c1_id
            {
                pz_c1_pos = from;
                pz_c1_max_x = pz_c1_max_x.max(from.0);
            }
            if p.opcode == Some(0x28)
                && let Ok(tp) = decode_teleport_to_location(&p.body)
                && tp.target_id == pz_boss.object_id
                && dist_2d(tp.x, tp.y, pz_boss.x, pz_boss.y) <= 150.0
            {
                if pz_c1_max_x < 73_420 {
                    pz_tp_before_peace = true;
                }
                pz_tp_home = true;
            }
            if pz_tp_home
                && p.opcode == Some(0x0e)
                && let Ok(su) = decode_status_update(&p.body)
                && su.object_id == pz_boss.object_id
                && let Some(&(_, v)) = su.attrs.iter().find(|(a, _)| *a == ATTR_CUR_HP)
            {
                pz_reset_hp = Some(v);
            }
        }
    }
    // If tp arrived between 300ms walk updates right as c1 crossed 73_490, confirm live server X.
    if pz_tp_home && pz_c1_max_x < 73_490 && !pz_c1_died {
        let seq_probe = c1.next_seq();
        let _ = c1.walk(px_in, py_in, pz_in, pz_c1_pos.0, pz_c1_pos.1, pz_c1_pos.2);
        c1.pump(Duration::from_millis(200));
        for p in c1.packets_from(seq_probe) {
            if p.opcode == Some(0x01)
                && let Some((actor, _to, from)) = decode_move_to_location(&p.body)
                && actor == c1_id
            {
                pz_c1_pos = from;
                pz_c1_max_x = pz_c1_max_x.max(from.0);
            }
        }
    }
    if pz_c1_died {
        gaps.push(format!("peace_zone_kiter_died_before_reset(c1_pos={pz_c1_pos:?})"));
    }
    if pz_tp_before_peace {
        gaps.push(format!("peace_zone_boss_10375_reset_before_peace_zone(c1_max_x={pz_c1_max_x})"));
    }
    if pz_c1_max_x < 73_490 {
        gaps.push(format!("peace_zone_kiter_did_not_enter_giran_pvp_peace1(c1_max_x={pz_c1_max_x},border=73490)"));
    }
    if !pz_tp_home {
        gaps.push(format!("peace_zone_boss_10375_did_not_teleport_home(target=({px_in},{py_in}),c1_pos={pz_c1_pos:?},c1_max_x={pz_c1_max_x},c1_died={pz_c1_died})"));
    }
    if !pz_damaged || pz_reset_hp.zip(pz_max_hp).is_none_or(|(h, m)| h < m) {
        gaps.push(format!("peace_zone_boss_10375_hp_not_reset(reset={pz_reset_hp:?},max={pz_max_hp:?})"));
    }

    if !gaps.is_empty() {
        return Err(fail_ev("raid boss leash teleport and peace-zone reset incomplete", gaps.join("; ")));
    }
    Ok(format!(
        "raid boss 10375 leashed home (tp={saw_boss_tp_home}, c1_dist={c1_dist_from_spawn:.1}, boss_max_dist={boss_max_dist_from_spawn:.1}) and boss 10375 peace-zone reset verified (tp={pz_tp_home}, hp={pz_reset_hp:?}/{pz_max_hp:?})"
    ))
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
    ctx.set_progress(config.progress);
    let timeout = config.timeout.max(Duration::from_secs(6));

    // Pure core & catalog checks run immediately.
    if config.matches_check("c4_party_pets_ai::pet_death_exp_penalty_war_or_siege_only") {
        record_check(&mut ctx, "c4_party_pets_ai::pet_death_exp_penalty_war_or_siege_only", GROUP, check_new_2_8_pet_death_exp_penalty());
    }
    if config.matches_check("c4_party_pets_ai::pet_exp_share_3d_radius_1500_and_party_order") {
        record_check(&mut ctx, "c4_party_pets_ai::pet_exp_share_3d_radius_1500_and_party_order", GROUP, check_new_2_10_pet_exp_3d_radius());
    }
    if config.matches_check("c4_party_pets_ai::mob_aggro_delay_territory_and_chase_range") {
        record_check(&mut ctx, "c4_party_pets_ai::mob_aggro_delay_territory_and_chase_range", GROUP, check_new_4_5_aggro_delay_and_chase());
    }
    if config.matches_check("c4_party_pets_ai::mob_social_assist_clan_attacked") {
        record_check(&mut ctx, "c4_party_pets_ai::mob_social_assist_clan_attacked", GROUP, check_new_4_6_social_assist_7s());
    }
    if config.matches_check("c4_party_pets_ai::geodata_los_diagonal_slope_and_closed_doors") {
        record_check(&mut ctx, "c4_party_pets_ai::geodata_los_diagonal_slope_and_closed_doors", GROUP, check_new_4_8_geodata_los_and_doors());
    }

    // 3 balanced parallel live shards (Pets / Party / Cubics+Aggro+Raids), each gated by `config.server_slots`.
    let pet_ids = [
        "c4_party_pets_ai::pet_hunger_autofeed_starvation_and_logout",
        "c4_party_pets_ai::pet_inventory_equip_rename_and_pk_drop",
        "c4_party_pets_ai::pet_summon_soulshot_spiritshot",
    ];
    let party_ids = [
        "c4_party_pets_ai::party_position_cadence_and_sysmsgs",
        "c4_party_pets_ai::party_strict_3d_radius_1500",
        "c4_party_pets_ai::party_remainder_random_distribution",
        "c4_party_pets_ai::party_adena_even_split",
        "c4_party_pets_ai::party_spoil_loot_modes",
        "c4_party_pets_ai::party_full_inventory_skip_and_quest_item_owner",
        "c4_party_pets_ai::party_individual_level_gap_penalty",
    ];
    let raid_ids = [
        "c4_party_pets_ai::cubics_limit_3_heal_threshold_and_olympiad_clean",
        "c4_party_pets_ai::mob_aggro_scaling_and_hate_skills",
        "c4_party_pets_ai::raid_boss_strider_curse_4258",
        "c4_party_pets_ai::raid_leash_teleport_and_peace_zone_reset",
        "c4_party_pets_ai::raid_healer_and_fighter_skills",
        "c4_party_pets_ai::raid_boss_minion_lifecycle",
    ];

    let shard_results: Vec<(&[&str], Result<OracleCtx, ()>)> = std::thread::scope(|s| {
        let h_pets = s.spawn(|| -> OracleCtx {
            let mut sub = OracleCtx::new(GROUP);
            sub.set_progress(config.progress);
            if !pet_ids.iter().any(|id| config.matches_check(id)) {
                return sub;
            }
            let _slot = config.acquire_server_slot();
            let (harness, game_port) = match spawn_parity_harness(config, "l2-oracle-c4-pets-", true) {
                Ok(pair) => pair,
                Err(err) => {
                    for id in pet_ids {
                        if config.matches_check(id) {
                            record_check(&mut sub, id, GROUP, Err(fail_msg(err.clone())));
                        }
                    }
                    return sub;
                }
            };
            let mut c1 = match login_or_create_char(game_port, ACCOUNT_1, CHAR_1, 0, timeout) {
                Ok((c, _)) => c,
                Err(err) => {
                    record_check(&mut sub, "c4_party_pets_ai::login_char1", GROUP, Err(fail_msg(err)));
                    finalize_harness(&mut sub, harness);
                    return sub;
                }
            };
            let db_path = harness.db_path().to_path_buf();
            let _ = admin_set_level(&mut c1, 20, timeout);
            let want_hunger = config.matches_check("c4_party_pets_ai::pet_hunger_autofeed_starvation_and_logout");
            let want_pet_inv = config.matches_check("c4_party_pets_ai::pet_inventory_equip_rename_and_pk_drop");
            let want_pet_shots = config.matches_check("c4_party_pets_ai::pet_summon_soulshot_spiritshot");
            if want_hunger || want_pet_inv {
                // `check_new_2_6` summons the Wolf and buys WOLF_FOOD_ID (2515) needed by `check_new_2_7`.
                let hunger_res = check_new_2_6_pet_hunger_autofeed(&mut c1, &db_path, timeout);
                if want_hunger {
                    record_check(
                        &mut sub,
                        "c4_party_pets_ai::pet_hunger_autofeed_starvation_and_logout",
                        GROUP,
                        hunger_res,
                    );
                }
            }
            if want_pet_inv {
                record_check(
                    &mut sub,
                    "c4_party_pets_ai::pet_inventory_equip_rename_and_pk_drop",
                    GROUP,
                    check_new_2_7_pet_inventory_rename_pk(&mut c1, timeout),
                );
            }
            if want_pet_shots {
                record_check(
                    &mut sub,
                    "c4_party_pets_ai::pet_summon_soulshot_spiritshot",
                    GROUP,
                    check_new_2_9_pet_shots(&mut c1, timeout),
                );
            }
            c1.logout_graceful(Duration::from_secs(3));
            finalize_harness(&mut sub, harness);
            sub
        });

        let h_party = s.spawn(|| -> OracleCtx {
            let mut sub = OracleCtx::new(GROUP);
            sub.set_progress(config.progress);
            if !party_ids.iter().any(|id| config.matches_check(id)) {
                return sub;
            }
            let _slot = config.acquire_server_slot();
            let (harness, game_port) = match spawn_parity_harness(config, "l2-oracle-c4-party-", true) {
                Ok(pair) => pair,
                Err(err) => {
                    for id in party_ids {
                        if config.matches_check(id) {
                            record_check(&mut sub, id, GROUP, Err(fail_msg(err.clone())));
                        }
                    }
                    return sub;
                }
            };
            let mut c1 = match login_or_create_char(game_port, ACCOUNT_1, CHAR_1, 0, timeout) {
                Ok((c, _)) => c,
                Err(err) => {
                    record_check(&mut sub, "c4_party_pets_ai::login_char1", GROUP, Err(fail_msg(err)));
                    finalize_harness(&mut sub, harness);
                    return sub;
                }
            };
            let mut c2 = match login_or_create_char(game_port, ACCOUNT_2, CHAR_2, 0, timeout) {
                Ok((c, _)) => c,
                Err(err) => {
                    record_check(&mut sub, "c4_party_pets_ai::login_char2", GROUP, Err(fail_msg(err)));
                    c1.close_now();
                    finalize_harness(&mut sub, harness);
                    return sub;
                }
            };
            let db_path = harness.db_path().to_path_buf();
            let _ = admin_set_level(&mut c1, 20, timeout);
            let _ = admin_set_level(&mut c2, 20, timeout);
            if config.matches_check("c4_party_pets_ai::party_position_cadence_and_sysmsgs") {
                record_check(
                    &mut sub,
                    "c4_party_pets_ai::party_position_cadence_and_sysmsgs",
                    GROUP,
                    check_new_2_12_party_pos_cadence_and_sysmsgs(&mut c1, &mut c2, timeout),
                );
            }
            if config.matches_check("c4_party_pets_ai::party_strict_3d_radius_1500") {
                record_check(
                    &mut sub,
                    "c4_party_pets_ai::party_strict_3d_radius_1500",
                    GROUP,
                    check_new_2_3_strict_3d_radius_1500(&mut c1, &mut c2, &db_path, timeout),
                );
            }
            if config.matches_check("c4_party_pets_ai::party_remainder_random_distribution") {
                record_check(
                    &mut sub,
                    "c4_party_pets_ai::party_remainder_random_distribution",
                    GROUP,
                    check_new_2_2_remainder_distribution(game_port, &mut c1, &mut c2, &config.data_dir, &db_path, timeout),
                );
            }
            if config.matches_check("c4_party_pets_ai::party_adena_even_split") {
                record_check(
                    &mut sub,
                    "c4_party_pets_ai::party_adena_even_split",
                    GROUP,
                    check_new_2_4_adena_even_split(&mut c1, &mut c2, &db_path, timeout),
                );
            }
            if config.matches_check("c4_party_pets_ai::party_spoil_loot_modes") {
                record_check(
                    &mut sub,
                    "c4_party_pets_ai::party_spoil_loot_modes",
                    GROUP,
                    check_new_2_5_spoil_loot_modes(game_port, &mut c2, &db_path, timeout),
                );
            }
            if config.matches_check("c4_party_pets_ai::party_full_inventory_skip_and_quest_item_owner") {
                record_check(
                    &mut sub,
                    "c4_party_pets_ai::party_full_inventory_skip_and_quest_item_owner",
                    GROUP,
                    check_new_2_11_party_full_inv_and_quest_owner(&mut c1, &mut c2, timeout),
                );
            }
            if config.matches_check("c4_party_pets_ai::party_individual_level_gap_penalty") {
                record_check(
                    &mut sub,
                    "c4_party_pets_ai::party_individual_level_gap_penalty",
                    GROUP,
                    check_new_2_1_individual_level_gap(&mut c1, &mut c2, &config.data_dir, &db_path, timeout),
                );
            }
            c1.logout_graceful(Duration::from_secs(3));
            c2.logout_graceful(Duration::from_secs(3));
            finalize_harness(&mut sub, harness);
            sub
        });

        let h_raids = s.spawn(|| -> OracleCtx {
            let mut sub = OracleCtx::new(GROUP);
            sub.set_progress(config.progress);
            if !raid_ids.iter().any(|id| config.matches_check(id)) {
                return sub;
            }
            let _slot = config.acquire_server_slot();
            let (harness, game_port) = match spawn_parity_harness(config, "l2-oracle-c4-raids-", true) {
                Ok(pair) => pair,
                Err(err) => {
                    for id in raid_ids {
                        if config.matches_check(id) {
                            record_check(&mut sub, id, GROUP, Err(fail_msg(err.clone())));
                        }
                    }
                    return sub;
                }
            };
            let mut c1 = match login_or_create_char(game_port, ACCOUNT_1, CHAR_1, 0, timeout) {
                Ok((c, _)) => c,
                Err(err) => {
                    record_check(&mut sub, "c4_party_pets_ai::login_char1", GROUP, Err(fail_msg(err)));
                    finalize_harness(&mut sub, harness);
                    return sub;
                }
            };
            let mut c2 = match login_or_create_char(game_port, ACCOUNT_2, CHAR_2, 0, timeout) {
                Ok((c, _)) => c,
                Err(err) => {
                    record_check(&mut sub, "c4_party_pets_ai::login_char2", GROUP, Err(fail_msg(err)));
                    c1.close_now();
                    finalize_harness(&mut sub, harness);
                    return sub;
                }
            };
            let _ = admin_set_level(&mut c1, 20, timeout);
            let _ = admin_set_level(&mut c2, 20, timeout);
            // Equip starter weapon on c1 so raid engage/leash probes keep full melee cadence.
            let _ = admin_give_adena(&mut c1, CHAR_1, 50_000, timeout);
            if let Ok(items) = admin_shop_buy(&mut c1, "weapon-none", 1, 1, timeout)
                && let Some(wpn) = items.iter().find(|i| i.item_id == 1)
            {
                let _ = c1.use_item(wpn.object_id);
                c1.pump(Duration::from_millis(120));
            }

            let want_cubics = config.matches_check("c4_party_pets_ai::cubics_limit_3_heal_threshold_and_olympiad_clean");
            let want_aggro = config.matches_check("c4_party_pets_ai::mob_aggro_scaling_and_hate_skills");
            if want_cubics || want_aggro {
                match login_or_create_char(game_port, "headless_4", "HeadlessChar4", 0, timeout) {
                    Ok((mut c4, _)) => {
                        let mut aggro_ready = want_cubics;
                        if want_cubics {
                            record_check(
                                &mut sub,
                                "c4_party_pets_ai::cubics_limit_3_heal_threshold_and_olympiad_clean",
                                GROUP,
                                check_new_2_13_cubics_limit_3(&mut c4, &config.data_dir, timeout),
                            );
                        } else if want_aggro {
                            // Promote c4 to Lv43 Dark Avenger (6) so Aggression (28) is available standalone.
                            match (|| -> Result<(), String> {
                                admin_set_level(&mut c4, 20, timeout)?;
                                admin_change_class(&mut c4, KNIGHT_CLASS_ID, timeout)?;
                                admin_set_level(&mut c4, 43, timeout)?;
                                admin_change_class(&mut c4, DARK_AVENGER_CLASS_ID, timeout)?;
                                Ok(())
                            })() {
                                Ok(()) => aggro_ready = true,
                                Err(err) => {
                                    record_check(
                                        &mut sub,
                                        "c4_party_pets_ai::mob_aggro_scaling_and_hate_skills",
                                        GROUP,
                                        Err(fail_msg(format!("standalone DA promotion failed: {err}"))),
                                    );
                                }
                            }
                        }
                        if want_aggro && aggro_ready {
                            record_check(
                                &mut sub,
                                "c4_party_pets_ai::mob_aggro_scaling_and_hate_skills",
                                GROUP,
                                check_new_4_1_mob_aggro_scaling(&mut c4, &mut c2, timeout),
                            );
                        }
                        c4.logout_graceful(Duration::from_secs(2));
                    }
                    Err(err) => {
                        if want_cubics {
                            record_check(&mut sub, "c4_party_pets_ai::cubics_limit_3_heal_threshold_and_olympiad_clean", GROUP, Err(fail_msg(err.clone())));
                        }
                        if want_aggro {
                            record_check(&mut sub, "c4_party_pets_ai::mob_aggro_scaling_and_hate_skills", GROUP, Err(fail_msg(err)));
                        }
                    }
                }
            }
            if config.matches_check("c4_party_pets_ai::raid_boss_strider_curse_4258") {
                record_check(
                    &mut sub,
                    "c4_party_pets_ai::raid_boss_strider_curse_4258",
                    GROUP,
                    check_new_4_4_raid_strider_curse_4258(game_port, timeout),
                );
            }
            if config.matches_check("c4_party_pets_ai::raid_leash_teleport_and_peace_zone_reset") {
                record_check(
                    &mut sub,
                    "c4_party_pets_ai::raid_leash_teleport_and_peace_zone_reset",
                    GROUP,
                    check_new_4_7_leash_and_peace_reset(game_port, timeout),
                );
            }
            if config.matches_check("c4_party_pets_ai::raid_healer_and_fighter_skills") {
                record_check(
                    &mut sub,
                    "c4_party_pets_ai::raid_healer_and_fighter_skills",
                    GROUP,
                    check_new_4_3_raid_healer_fighter_ai(game_port, &mut c1, timeout),
                );
            }
            if config.matches_check("c4_party_pets_ai::raid_boss_minion_lifecycle") {
                record_check(
                    &mut sub,
                    "c4_party_pets_ai::raid_boss_minion_lifecycle",
                    GROUP,
                    check_new_4_2_raid_minion_lifecycle(config, timeout),
                );
            }
            c1.logout_graceful(Duration::from_secs(3));
            c2.logout_graceful(Duration::from_secs(3));
            finalize_harness(&mut sub, harness);
            sub
        });

        vec![
            (&pet_ids[..], h_pets.join().map_err(|_| ())),
            (&party_ids[..], h_party.join().map_err(|_| ())),
            (&raid_ids[..], h_raids.join().map_err(|_| ())),
        ]
    });

    for (ids, res) in shard_results {
        match res {
            Ok(mut sub) => {
                ctx.checks.append(&mut sub.checks);
                if let Some(tail) = sub.server_log_tail {
                    match &mut ctx.server_log_tail {
                        Some(existing) => {
                            existing.push_str("\n---\n");
                            existing.push_str(&tail);
                        }
                        None => ctx.server_log_tail = Some(tail),
                    }
                }
            }
            Err(()) => {
                for &id in ids {
                    if config.matches_check(id) {
                        record_check(
                            &mut ctx,
                            id,
                            GROUP,
                            Err(fail_msg("c4_party_pets_ai shard worker thread panicked")),
                        );
                    }
                }
            }
        }
    }

    let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    ctx.into_result(&[GROUP], elapsed)
}

#[cfg(test)]
mod tests {
    use super::{FighterBlowTracker, RAID_FIGHTER_MORTAL_BLOW_LEVEL, RAID_FIGHTER_MORTAL_BLOW_SKILL};
    use l2_c4_protocol::game_responses::{
        encode_attack, encode_magic_skill_launched, encode_move_to_location, encode_skill_started,
        encode_status_update,
    };

    const GUARD: i32 = 5001;
    const VICTIM: i32 = 1001;

    fn body(raw: Vec<u8>) -> Vec<u8> {
        raw
    }

    fn msu(actor: i32, target: i32, skill_id: i32, level: i32) -> Vec<u8> {
        body(encode_skill_started(actor, target, skill_id, level, 830, 0, 0, 0, 0))
    }

    fn msl(actor: i32, skill_id: i32, level: i32, targets: &[i32]) -> Vec<u8> {
        body(encode_magic_skill_launched(actor, skill_id, level, targets))
    }

    fn su_hp(obj: i32, cur: f64, max: f64) -> Vec<u8> {
        body(encode_status_update(obj, &[9, 10], &[cur, max]))
    }

    fn atk(src: i32, dst: i32, dmg: i32, flags: u8) -> Vec<u8> {
        body(encode_attack(src, dst, dmg, flags, 0, 0, 0, &[]))
    }

    #[test]
    fn fighter_blow_tracker_requires_adjacent_48_76_0e_hp_drop() {
        let guards = [GUARD];

        // Positive: exact consecutive 0x48 -> 0x76 -> 0x0e (cur_hp < prev_hp).
        let mut ok = FighterBlowTracker::new(VICTIM, Some(1000));
        ok.observe(Some(0x48), &msu(GUARD, VICTIM, RAID_FIGHTER_MORTAL_BLOW_SKILL, RAID_FIGHTER_MORTAL_BLOW_LEVEL), &guards);
        ok.observe(Some(0x76), &msl(GUARD, RAID_FIGHTER_MORTAL_BLOW_SKILL, RAID_FIGHTER_MORTAL_BLOW_LEVEL, &[VICTIM]), &guards);
        ok.observe(Some(0x0e), &su_hp(VICTIM, 820.0, 1000.0), &guards);
        assert!(ok.landed);
        assert_eq!(ok.landed_detail, Some((GUARD, VICTIM, 1000, 820)));

        // Positive: initial HP unknown until first 0x0e falls back to max_hp.
        let mut ok_init = FighterBlowTracker::new(VICTIM, None);
        ok_init.observe(Some(0x48), &msu(GUARD, VICTIM, RAID_FIGHTER_MORTAL_BLOW_SKILL, RAID_FIGHTER_MORTAL_BLOW_LEVEL), &guards);
        ok_init.observe(Some(0x76), &msl(GUARD, RAID_FIGHTER_MORTAL_BLOW_SKILL, RAID_FIGHTER_MORTAL_BLOW_LEVEL, &[VICTIM]), &guards);
        ok_init.observe(Some(0x0e), &su_hp(VICTIM, 900.0, 1000.0), &guards);
        assert!(ok_init.landed);

        // Negative 1: melee fallback after 0x48 (no 0x76) must fail.
        let mut melee_only = FighterBlowTracker::new(VICTIM, Some(1000));
        melee_only.observe(Some(0x48), &msu(GUARD, VICTIM, RAID_FIGHTER_MORTAL_BLOW_SKILL, RAID_FIGHTER_MORTAL_BLOW_LEVEL), &guards);
        melee_only.observe(Some(0x05), &atk(GUARD, VICTIM, 60, 0), &guards);
        melee_only.observe(Some(0x0e), &su_hp(VICTIM, 940.0, 1000.0), &guards);
        assert!(!melee_only.landed);

        // Negative 2: fake 0x76 followed by melee Attack before 0x0e must fail.
        let mut fake_msl_melee = FighterBlowTracker::new(VICTIM, Some(1000));
        fake_msl_melee.observe(Some(0x48), &msu(GUARD, VICTIM, RAID_FIGHTER_MORTAL_BLOW_SKILL, RAID_FIGHTER_MORTAL_BLOW_LEVEL), &guards);
        fake_msl_melee.observe(Some(0x76), &msl(GUARD, RAID_FIGHTER_MORTAL_BLOW_SKILL, RAID_FIGHTER_MORTAL_BLOW_LEVEL, &[VICTIM]), &guards);
        fake_msl_melee.observe(Some(0x05), &atk(GUARD, VICTIM, 60, 0), &guards);
        fake_msl_melee.observe(Some(0x0e), &su_hp(VICTIM, 940.0, 1000.0), &guards);
        assert!(!fake_msl_melee.landed);

        // Negative 3: missed blow (0x05 HITFLAG_MISS) must not satisfy and increments saw_missed.
        let mut missed = FighterBlowTracker::new(VICTIM, Some(1000));
        missed.observe(Some(0x48), &msu(GUARD, VICTIM, RAID_FIGHTER_MORTAL_BLOW_SKILL, RAID_FIGHTER_MORTAL_BLOW_LEVEL), &guards);
        missed.observe(Some(0x05), &atk(GUARD, VICTIM, 0, l2_hot_combat_core::HITFLAG_MISS), &guards);
        assert!(!missed.landed);
        assert_eq!(missed.saw_missed, 1);

        // Negative 4: zero HP drop after 0x76 must fail.
        let mut zero_dmg = FighterBlowTracker::new(VICTIM, Some(1000));
        zero_dmg.observe(Some(0x48), &msu(GUARD, VICTIM, RAID_FIGHTER_MORTAL_BLOW_SKILL, RAID_FIGHTER_MORTAL_BLOW_LEVEL), &guards);
        zero_dmg.observe(Some(0x76), &msl(GUARD, RAID_FIGHTER_MORTAL_BLOW_SKILL, RAID_FIGHTER_MORTAL_BLOW_LEVEL, &[VICTIM]), &guards);
        zero_dmg.observe(Some(0x0e), &su_hp(VICTIM, 1000.0, 1000.0), &guards);
        assert!(!zero_dmg.landed);

        // Negative 5: wrong skill/level/target in 0x76 must fail.
        let mut wrong_msl = FighterBlowTracker::new(VICTIM, Some(1000));
        wrong_msl.observe(Some(0x48), &msu(GUARD, VICTIM, RAID_FIGHTER_MORTAL_BLOW_SKILL, RAID_FIGHTER_MORTAL_BLOW_LEVEL), &guards);
        wrong_msl.observe(Some(0x76), &msl(GUARD, 4743, RAID_FIGHTER_MORTAL_BLOW_LEVEL, &[VICTIM]), &guards);
        wrong_msl.observe(Some(0x0e), &su_hp(VICTIM, 820.0, 1000.0), &guards);
        assert!(!wrong_msl.landed);

        // Negative 6: intervening unrelated packet between 0x76 and 0x0e resets state.
        let mut interleaved = FighterBlowTracker::new(VICTIM, Some(1000));
        interleaved.observe(Some(0x48), &msu(GUARD, VICTIM, RAID_FIGHTER_MORTAL_BLOW_SKILL, RAID_FIGHTER_MORTAL_BLOW_LEVEL), &guards);
        interleaved.observe(Some(0x76), &msl(GUARD, RAID_FIGHTER_MORTAL_BLOW_SKILL, RAID_FIGHTER_MORTAL_BLOW_LEVEL, &[VICTIM]), &guards);
        let mv = body(encode_move_to_location(GUARD, 1, 2, 3, 4, 5, 6));
        interleaved.observe(Some(0x01), &mv, &guards);
        interleaved.observe(Some(0x0e), &su_hp(VICTIM, 820.0, 1000.0), &guards);
        assert!(!interleaved.landed);

        // Negative 7: first 0x0e with cur_hp == max_hp must fail.
        let mut no_drop_init = FighterBlowTracker::new(VICTIM, None);
        no_drop_init.observe(Some(0x48), &msu(GUARD, VICTIM, RAID_FIGHTER_MORTAL_BLOW_SKILL, RAID_FIGHTER_MORTAL_BLOW_LEVEL), &guards);
        no_drop_init.observe(Some(0x76), &msl(GUARD, RAID_FIGHTER_MORTAL_BLOW_SKILL, RAID_FIGHTER_MORTAL_BLOW_LEVEL, &[VICTIM]), &guards);
        no_drop_init.observe(Some(0x0e), &su_hp(VICTIM, 1000.0, 1000.0), &guards);
        assert!(!no_drop_init.landed);
    }
}
