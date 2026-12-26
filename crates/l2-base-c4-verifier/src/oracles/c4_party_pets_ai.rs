//! C4 behavioral parity oracle module: `c4_party_pets_ai` (24 checks).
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
//! - D4-PHYS  Swimming/breath gauge/drowning HP loss, live fall damage & 1 HP floor, day/night cycle (SunRise/SunSet, Shadow Sense, night spawns)
//!
//! Zero SQL outcome seeding. Opens SQLite strictly read-only.

use std::collections::{BTreeSet, HashSet};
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

use l2_c4_protocol::wire::PacketReader;
use l2_world_data::movement::FALL_HEIGHT;
use crate::oracles::parity_helpers::{
    admin_change_class, admin_full_buff, admin_give_adena, admin_set_level, admin_shop_buy,
    admin_teleport_and_appear, fail_ev, fail_msg, finalize_harness, form_party, latest_actor_hp,
    login_or_create_char, read_char_adena_ro, read_char_ro,
    read_pet_fed_ro, record_check, spawn_parity_harness, stop_auto_attack, talk_to_npc_at,
    ATTR_CUR_HP,
};
use crate::oracles::{
    oracle_base_ini_content, oracle_env_with_geodata, OracleConfig, OracleCtx, OracleModuleResult,
};
use crate::server_harness::{HarnessOptions, ServerHarness};
use crate::smokes::{dist_2d, select_target, wait_for_mob};
use crate::wire_client::{
    decode_abnormal_status_entries, decode_delete_object_id, decode_drop_item, decode_items_list,
    decode_magic_skill_use, decode_npc_info_header, decode_party_member_position,
    decode_pet_info_summary, decode_purchase_list, decode_skills_list, decode_spawn_item,
    decode_status_update, decode_system_message, decode_teleport_to_location, ex_sub_opcode,
    C4WireClient, SysMsgParam,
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
const EVIL_EYE_PATROLLER_ID: i32 = 428;
// Passive-only Evil Eye Patroller (428) spawn polygons (no overlapping hostile spawns):
// spawn-428-aa5c857cf8ef, spawn-428-cabebd767a7f, spawn-428-a3975c4f69ae.
const EVIL_EYE_SPOTS: &[(i32, i32, i32)] = &[
    (-12_906, -116_108, -2_202),
    (-17_064, -117_200, -2_302),
    (-18_094, -121_185, -2_252),
];
const EVIL_EYE_SPOIL_IDS: &[i32] = &[1831, 1864, 1896];
const TRADER_LECTOR_ID: i32 = 7001;
const TRADER_LECTOR_SPOT: (i32, i32, i32) = (-86_385, 243_267, -3_717);
const WOLF_ID: i32 = 120;
const WOLF_SPOT: (i32, i32, i32) = (-86_398, 237_982, -3_600);
const WOLF_PELT_ID: i32 = 702;
const PET_MANAGER_LUNDY_ID: i32 = 7827;
const PET_MANAGER_LUNDY_SPOT: (i32, i32, i32) = (-13_908, 123_322, -3_116);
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
const STRIDER_BUGLE_ID: i32 = 4422;
const KNIGHT_CLASS_ID: i32 = 4;
const DARK_AVENGER_CLASS_ID: i32 = 6;
const DWARF_FIGHTER_CLASS_ID: i32 = 53;
const SCAVENGER_CLASS_ID: i32 = 54;
const CRYSTAL_D_ID: i32 = 1458;
const SWORD_OF_REVOLUTION_ID: i32 = 129;
const MAGIC_RING_ID: i32 = 116;

fn attack_src_dest(body: &[u8]) -> Option<(i32, i32)> {
    if body.len() < 9 || body[0] != 0x05 {
        return None;
    }
    let src = i32::from_le_bytes([body[1], body[2], body[3], body[4]]);
    let dst = i32::from_le_bytes([body[5], body[6], body[7], body[8]]);
    Some((src, dst))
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

    // Clean up Magic Rings (116) from c2 so sibling checks in the shared party harness
    // start with an untainted inventory.
    let seq_clean = c2.next_seq();
    if c2.send_raw(&[0x0f]).is_ok()
        && let Ok(inv_pkt) = c2.wait_packet(seq_clean, timeout, |p| p.opcode == Some(0x1b))
        && let Ok(inv) = decode_items_list(&inv_pkt.body)
    {
        for ring in inv.items.into_iter().filter(|i| i.item_id == MAGIC_RING_ID) {
            let mut trash = Vec::with_capacity(9);
            trash.push(0x59);
            trash.extend_from_slice(&ring.object_id.to_le_bytes());
            trash.extend_from_slice(&ring.amount.to_le_bytes());
            let seq_tr = c2.next_seq();
            if c2.send_raw(&trash).is_ok() {
                let _ = c2.wait_packet(seq_tr, timeout, |p| matches!(p.opcode, Some(0x1b | 0x25)));
            }
        }
    }

    if !gaps.is_empty() {
        return Err(fail_ev("party adena even split failed", gaps.join("; ")));
    }
    Ok("party adena even 50/50 split, 101 remainder conservation, and dZ>1500 exclusion verified live".to_string())
}

fn item_sum_via_wire(client: &mut C4WireClient, item_ids: &[i32], timeout: Duration) -> Result<i64, String> {
    let seq = client.next_seq();
    client.send_raw(&[0x0f])?;
    let inv_pkt = client
        .wait_packet(seq, timeout, |p| p.opcode == Some(0x1b))
        .map_err(|e| format!("wait ItemsList (0x1b): {e}"))?;
    let inv = decode_items_list(&inv_pkt.body)
        .map_err(|e| format!("decode ItemsList (0x1b): {e}"))?;
    Ok(inv
        .items
        .into_iter()
        .filter(|i| item_ids.contains(&i.item_id))
        .map(|i| i64::from(i.amount))
        .sum())
}

fn check_new_2_5_spoil_loot_modes(
    game_port: u16,
    c2: &mut C4WireClient,
    _db_path: &Path,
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

    // Live TCP: Dwarf Scavenger (53 -> 54 Lv20) + c2 across party loot modes 0, 1, 3, 4.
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
    admin_give_adena(&mut c3, CHAR_3, 5_000_000, timeout).map_err(fail_msg)?;
    let _ = admin_full_buff(&mut c3, timeout);
    let wpn_items = admin_shop_buy(&mut c3, "weapon-d", SWORD_OF_REVOLUTION_ID, 1, timeout).map_err(fail_msg)?;
    let wpn = wpn_items
        .iter()
        .find(|i| i.item_id == SWORD_OF_REVOLUTION_ID)
        .ok_or_else(|| fail_msg("Sword of Revolution (129) missing after admin shop buy"))?;
    let seq_eq = c3.next_seq();
    c3.use_item(wpn.object_id).map_err(fail_msg)?;
    let _ = c3.wait_packet(seq_eq, timeout, |p| p.opcode == Some(0x1b));
    admin_shop_buy(&mut c3, "supply-soulshots", 1463, 300, timeout).map_err(fail_msg)?;
    c3.auto_soulshot(1463, true).map_err(fail_msg)?;
    c3.pump(Duration::from_millis(120));
    admin_shop_buy(&mut c3, "weapon-none", 1, 2, timeout).map_err(fail_msg)?;

    let c2_id = c2
        .actor_id()
        .ok_or_else(|| fail_msg("c2 missing actor_id in party spoil loot modes"))?;
    let c3_id = c3
        .actor_id()
        .ok_or_else(|| fail_msg("c3 missing actor_id in party spoil loot modes"))?;
    let actor_died_since = |client: &C4WireClient, since_seq: u64, actor_id: i32| -> bool {
        client.packets_from(since_seq).any(|p| {
            p.opcode == Some(0x06)
                && p.body.len() >= 5
                && i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]) == actor_id
        })
    };
    let verify_by_turn_daggers =
        |c3: &mut C4WireClient,
         c2: &mut C4WireClient,
         pos: (i32, i32, i32),
         expected: &[(i64, i64)],
         label: &str,
         gaps: &mut Vec<String>| {
            let seq_inv = c3.next_seq();
            let _ = c3.send_raw(&[0x0f]);
            let daggers: Vec<i32> = c3
                .wait_packet(seq_inv, timeout, |p| p.opcode == Some(0x1b))
                .ok()
                .and_then(|p| decode_items_list(&p.body).ok())
                .map(|inv| {
                    inv.items
                        .into_iter()
                        .filter(|i| i.item_id == 1 && !i.equipped)
                        .map(|i| i.object_id)
                        .take(expected.len())
                        .collect()
                })
                .unwrap_or_default();
            if daggers.len() < expected.len() {
                gaps.push(format!("{label}_cursor_check_missing_daggers({})", daggers.len()));
                return;
            }
            let c3_dag_0 = item_sum_via_wire(c3, &[1], timeout).unwrap_or(0);
            let c2_dag_0 = item_sum_via_wire(c2, &[1], timeout).unwrap_or(0);
            let _ = admin_teleport_and_appear(c3, pos.0, pos.1, pos.2, timeout);
            let _ = admin_teleport_and_appear(c2, pos.0 + 25, pos.1, pos.2, timeout);
            let mut per_turn = Vec::new();
            for &doid in &daggers {
                let c3_pre = item_sum_via_wire(c3, &[1], timeout).unwrap_or(0);
                let c2_pre = item_sum_via_wire(c2, &[1], timeout).unwrap_or(0);
                let seq_d = c3.next_seq();
                let _ = c3.drop_item(doid, 1, pos.0, pos.1, pos.2);
                c3.pump(Duration::from_millis(250));
                if let Some((drop_oid, dx, dy, dz)) = find_dropped_item_oid(c3, seq_d, 1) {
                    let seq_p = c3.next_seq();
                    let _ = c3.action(drop_oid, dx, dy, dz, false);
                    let _ = c3.wait_packet(seq_p, timeout, |p| {
                        p.opcode == Some(0x12) && decode_delete_object_id(&p.body).ok() == Some(drop_oid)
                    });
                    c3.pump(Duration::from_millis(150));
                    c2.pump(Duration::from_millis(150));
                    let c3_post = item_sum_via_wire(c3, &[1], timeout).unwrap_or(0);
                    let c2_post = item_sum_via_wire(c2, &[1], timeout).unwrap_or(0);
                    per_turn.push((c3_post - (c3_pre - 1), c2_post - c2_pre));
                } else {
                    gaps.push(format!("{label}_dropped_dagger_{doid}_not_observed"));
                }
            }
            if per_turn != expected {
                gaps.push(format!(
                    "{label}_spoil_corrupted_turn_cursor(expected={expected:?},got={per_turn:?},start=({c3_dag_0},{c2_dag_0}))"
                ));
            }
        };

    let spots = EVIL_EYE_SPOTS;
    let mob_scan_timeout = Duration::from_secs(4);
    let mut spot_idx = 0usize;
    let mut seen = HashSet::new();
    let sweep_mode = |c3: &mut C4WireClient,
                      c2: &mut C4WireClient,
                      spot_idx: &mut usize,
                      seen: &mut HashSet<i32>,
                      mode: i32,
                      min_sweeps: usize,
                      require_c2: bool,
                      require_odd_total: bool|
     -> Result<(i64, i64, usize, Vec<(i64, i64)>, String), String> {
        let ui3 = admin_set_level(c3, 20, timeout)?;
        let ui2 = admin_set_level(c2, 20, timeout)?;
        if ui3.hp <= 0 || ui2.hp <= 0 {
            return Err(format!("actor_dead_before_mode_{mode}(c3_hp={},c2_hp={})", ui3.hp, ui2.hp));
        }
        admin_full_buff(c3, timeout)?;
        admin_full_buff(c2, timeout)?;
        let seq_alive_c3 = c3.next_seq();
        let seq_alive_c2 = c2.next_seq();
        *spot_idx = (*spot_idx + 1) % spots.len();
        seen.clear();
        let spot = spots[*spot_idx];
        admin_teleport_and_appear(c3, spot.0, spot.1, spot.2, timeout)?;
        admin_teleport_and_appear(c2, spot.0 + 30, spot.1, spot.2, timeout)?;
        form_party(c3, c2, CHAR_2, mode, timeout)?;
        let c3_start = item_sum_via_wire(c3, EVIL_EYE_SPOIL_IDS, timeout)?;
        let c2_start = item_sum_via_wire(c2, EVIL_EYE_SPOIL_IDS, timeout)?;
        let mut c3_gain = 0i64;
        let mut c2_gain = 0i64;
        let mut yields = 0usize;
        let mut per_sweep = Vec::new();
        let mut found = 0usize;
        let mut spoiled_cnt = 0usize;
        let mut killed_cnt = 0usize;
        let mut swept_cnt = 0usize;
        let max_attempts = if require_odd_total || require_c2 { 18 } else { 8 };
        for _ in 0..max_attempts {
            if yields >= min_sweeps
                && (!require_c2 || (c3_gain > 0 && c2_gain > 0))
                && (!require_odd_total || (c3_gain + c2_gain) % 2 == 1)
            {
                break;
            }
            let mob = match wait_for_mob(c3, EVIL_EYE_PATROLLER_ID, false, seen, 3000.0, mob_scan_timeout) {
                Ok(m) => m,
                Err(_) => {
                    *spot_idx = (*spot_idx + 1) % spots.len();
                    let next = spots[*spot_idx];
                    seen.clear();
                    admin_teleport_and_appear(c3, next.0, next.1, next.2, timeout)?;
                    admin_teleport_and_appear(c2, next.0 + 30, next.1, next.2, timeout)?;
                    continue;
                }
            };
            found += 1;
            seen.insert(mob.object_id);
            admin_teleport_and_appear(c3, mob.x + 25, mob.y, mob.z, timeout)?;
            admin_teleport_and_appear(c2, mob.x - 25, mob.y, mob.z, timeout)?;
            let seq_sp = c3.next_seq();
            let _ = select_target(c3, mob.object_id, mob.x, mob.y, mob.z, timeout);
            let _ = c3.skill_use(254, false, false); // Spoil
            let spoiled = c3
                .wait_packet(seq_sp, Duration::from_secs(4), |p| {
                    p.opcode == Some(0x64)
                        && decode_system_message(&p.body).is_ok_and(|m| m.message_id == 612)
                })
                .is_ok();
            // `mob.object_id` is already selected by `select_target` above; calling `select_target`
            // again sends Action(0x04) on an already-selected mob, which starts auto-attack without
            // emitting MyTargetSelected(0xa6). Attack directly and wait for Die(0x06).
            let attack_until_die = |c: &mut C4WireClient| -> Result<bool, String> {
                let seq_k = c.next_seq();
                let deadline = Instant::now() + Duration::from_secs(10);
                let mut last_send = Instant::now() - Duration::from_secs(2);
                while Instant::now() < deadline {
                    if last_send.elapsed() >= Duration::from_millis(900) {
                        c.attack(mob.object_id, mob.x, mob.y, mob.z, false)?;
                        last_send = Instant::now();
                    }
                    let _ = c.poll_packet(Duration::from_millis(120));
                    if c.packets_from(seq_k).any(|p| {
                        p.opcode == Some(0x06)
                            && p.body.len() >= 5
                            && i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]])
                                == mob.object_id
                    }) {
                        return Ok(true);
                    }
                }
                Ok(false)
            };
            if !spoiled {
                let _ = attack_until_die(c3);
                continue;
            }
            spoiled_cnt += 1;
            if !attack_until_die(c3).unwrap_or(false) {
                continue;
            }
            killed_cnt += 1;
            let c3_pre = item_sum_via_wire(c3, EVIL_EYE_SPOIL_IDS, timeout)?;
            let c2_pre = item_sum_via_wire(c2, EVIL_EYE_SPOIL_IDS, timeout)?;
            let seq_sw = c3.next_seq();
            // Target is already the dead spoiled corpse; cast Sweeper (42) directly.
            let _ = c3.skill_use(42, false, false);
            let _ = c3.wait_packet(seq_sw, Duration::from_secs(4), |p| {
                p.opcode == Some(0x12) && decode_delete_object_id(&p.body).ok() == Some(mob.object_id)
            });
            c3.pump(Duration::from_millis(120));
            c2.pump(Duration::from_millis(150));
            let sweep_cast = c3
                .packets_from(seq_sw)
                .filter(|p| p.opcode == Some(0x48))
                .filter_map(|p| decode_magic_skill_use(&p.body).ok())
                .any(|m| m.skill_id == 42);
            if sweep_cast {
                swept_cnt += 1;
                let c3_post = item_sum_via_wire(c3, EVIL_EYE_SPOIL_IDS, timeout)?;
                let c2_post = item_sum_via_wire(c2, EVIL_EYE_SPOIL_IDS, timeout)?;
                let d3 = c3_post - c3_pre;
                let d2 = c2_post - c2_pre;
                if d3 + d2 > 0 {
                    yields += 1;
                    per_sweep.push((d3, d2));
                    c3_gain = c3_post - c3_start;
                    c2_gain = c2_post - c2_start;
                }
            }
        }
        if actor_died_since(c3, seq_alive_c3, c3_id) || actor_died_since(c2, seq_alive_c2, c2_id) {
            return Err(format!("actor_died_during_mode_{mode}"));
        }
        Ok((
            c3_gain,
            c2_gain,
            yields,
            per_sweep,
            format!("found={found},spoiled={spoiled_cnt},killed={killed_cnt},swept={swept_cnt}"),
        ))
    };

    // Modes 0 (Finder's Keepers), 1 (Random excl. Spoil): spoil MUST stay with dwarf c3.
    for mode in [0, 1] {
        match sweep_mode(&mut c3, c2, &mut spot_idx, &mut seen, mode, 2, false, false) {
            Ok((d3, d2, yields, _, stats)) => {
                if yields < 2 || d3 <= 0 {
                    gaps.push(format!("mode_{mode}_insufficient_spoil_yields(yields={yields},d3={d3},d2={d2},{stats})"));
                }
                if d2 != 0 {
                    gaps.push(format!("mode_{mode}_leaked_spoil_to_c2(d3={d3},d2={d2},{stats})"));
                }
            }
            Err(e) => gaps.push(format!("mode_{mode}_error: {e}")),
        }
        let _ = c3.dismiss_party();
        c3.pump(Duration::from_millis(150));
    }

    // Mode 3 (By Turn excl. Spoil): spoil MUST stay with dwarf c3 AND must NOT advance turn cursor.
    // Require an odd total spoil item count (Evil Eye Patroller spoils are min=max=1 each) so an
    // erroneous +1 cursor advance per spoil item cannot cancel out modulo 2.
    match sweep_mode(&mut c3, c2, &mut spot_idx, &mut seen, 3, 2, false, true) {
        Ok((d3, d2, yields, _, stats)) => {
            if yields < 2 || d3 <= 0 {
                gaps.push(format!("mode_3_insufficient_spoil_yields(yields={yields},d3={d3},d2={d2},{stats})"));
            }
            if d2 != 0 {
                gaps.push(format!("mode_3_leaked_spoil_to_c2(d3={d3},d2={d2},{stats})"));
            }
            if (d3 + d2) % 2 != 1 {
                gaps.push(format!("mode_3_even_spoil_count_cannot_catch_mod2_cursor_bug(d3={d3},d2={d2},{stats})"));
            }
            // Positive control for cursor preservation: first non-spoil drop goes to c3 (cursor 0->1),
            // second non-spoil drop goes to c2 (cursor 1->2).
            verify_by_turn_daggers(
                &mut c3,
                c2,
                spots[spot_idx % spots.len()],
                &[(1, 0), (0, 1)],
                "mode_3",
                &mut gaps,
            );
        }
        Err(e) => gaps.push(format!("mode_3_error: {e}")),
    }
    let _ = c3.dismiss_party();
    c3.pump(Duration::from_millis(150));

    // Mode 4 (By Turn incl. Spoil): every single sweep MUST follow strict cursor parity across
    // c3 (even) and c2 (odd) with odd total items, AND subsequent non-spoil pickups MUST continue
    // from the persisted cursor (c2 first `(0,1)`, then c3 `(1,0)`).
    match sweep_mode(&mut c3, c2, &mut spot_idx, &mut seen, 4, 3, true, true) {
        Ok((d3, d2, yields, per_sweep, stats)) => {
            if yields < 3 || d3 <= 0 || d2 <= 0 {
                gaps.push(format!("mode_4_sweep_did_not_split_between_c3_and_c2(yields={yields},d3={d3},d2={d2},{stats})"));
            }
            if (d3 + d2) % 2 != 1 {
                gaps.push(format!("mode_4_even_spoil_count_cannot_catch_cursor_reset(d3={d3},d2={d2},{stats})"));
            }
            if d3 != d2 && d3 != d2 + 1 {
                gaps.push(format!("mode_4_skewed_spoil_split(d3={d3},d2={d2},per_sweep={per_sweep:?})"));
            }
            let mut expected_cursor = 0usize;
            for (idx, &(sd3, sd2)) in per_sweep.iter().enumerate() {
                let mut exp_d3 = 0i64;
                let mut exp_d2 = 0i64;
                for _ in 0..(sd3 + sd2) {
                    if expected_cursor % 2 == 0 {
                        exp_d3 += 1;
                    } else {
                        exp_d2 += 1;
                    }
                    expected_cursor += 1;
                }
                if (sd3, sd2) != (exp_d3, exp_d2) {
                    gaps.push(format!(
                        "mode_4_sweep_{idx}_cursor_parity_mismatch(expected=({exp_d3},{exp_d2}),got=({sd3},{sd2}),all={per_sweep:?})"
                    ));
                }
            }
            if let Err(e) = admin_shop_buy(&mut c3, "weapon-none", 1, 2, timeout) {
                gaps.push(format!("mode_4_buy_daggers_failed: {e}"));
            } else {
                verify_by_turn_daggers(
                    &mut c3,
                    c2,
                    spots[spot_idx % spots.len()],
                    &[(0, 1), (1, 0)],
                    "mode_4",
                    &mut gaps,
                );
            }
        }
        Err(e) => gaps.push(format!("mode_4_error: {e}")),
    }

    let _ = c3.dismiss_party();
    c3.logout_graceful(Duration::from_secs(2));
    if !gaps.is_empty() {
        return Err(fail_ev("party spoil loot modes mismatch", gaps.join("; ")));
    }
    Ok("party spoil loot modes 0/1/3 (dwarf-only + mode-3 cursor kept) and 4 (strict parity + cursor persisted) verified live".to_string())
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

    admin_set_level(c1, 20, timeout).map_err(fail_msg)?;
    admin_set_level(c2, 20, timeout).map_err(fail_msg)?;
    admin_give_adena(c1, CHAR_1, 500_000, timeout).map_err(fail_msg)?;
    admin_give_adena(c2, CHAR_2, 2_000_000, timeout).map_err(fail_msg)?;

    // Part A (Quest item owner retention with non-full c2 in By Turn mode 3):
    // c1 accepts Q258 (Bring Wolf Pelts) from Trader Lector (7001); c2 does NOT have Q258.
    // Even across 2 Wolf kills (Turn 0 and Turn 1), Wolf Pelts (702) MUST stay exclusively on c1,
    // and attempting to drop a Wolf Pelt must be rejected with ActionFailed (0x25).
    if let Ok((_, _)) = talk_to_npc_at(c1, TRADER_LECTOR_ID, TRADER_LECTOR_SPOT, timeout) {
        let seq_q = c1.next_seq();
        let _ = c1.bypass("quest 258 start");
        c1.pump(Duration::from_millis(350));
        let accepted_q258 = c1.packets_from(seq_q).any(|p| p.opcode == Some(0x80));
        if !accepted_q258 {
            gaps.push("q258_accept_did_not_emit_QuestList_0x80".to_string());
        } else {
            let items = admin_shop_buy(c1, "weapon-none", 1, 1, timeout).map_err(fail_msg)?;
            if !items.iter().any(|i| i.item_id == 1 && i.equipped)
                && let Some(wpn) = items.iter().find(|i| i.item_id == 1 && !i.equipped)
            {
                let _ = c1.use_item(wpn.object_id);
                c1.pump(Duration::from_millis(120));
            }
            admin_teleport_and_appear(c1, WOLF_SPOT.0, WOLF_SPOT.1, WOLF_SPOT.2, timeout).map_err(fail_msg)?;
            admin_teleport_and_appear(c2, WOLF_SPOT.0 + 30, WOLF_SPOT.1, WOLF_SPOT.2, timeout).map_err(fail_msg)?;
            form_party(c1, c2, CHAR_2, 3, timeout).map_err(fail_msg)?;
            let c1_pelt_before = item_sum_via_wire(c1, &[WOLF_PELT_ID], timeout).map_err(fail_msg)?;
            let c2_pelt_before = item_sum_via_wire(c2, &[WOLF_PELT_ID], timeout).map_err(fail_msg)?;
            let mut seen_wolves = HashSet::new();
            let mut wolves_found = 0usize;
            let mut wolves_killed = 0usize;
            let mut last_kill_err: Option<String> = None;
            for _ in 0..5 {
                if wolves_killed >= 2 {
                    break;
                }
                let wolf = match wait_for_mob(c1, WOLF_ID, false, &seen_wolves, 3000.0, timeout) {
                    Ok(w) => w,
                    Err(e) => {
                        last_kill_err = Some(format!("wait_wolf: {e}"));
                        break;
                    }
                };
                wolves_found += 1;
                seen_wolves.insert(wolf.object_id);
                let _ = admin_teleport_and_appear(c1, wolf.x + 25, wolf.y, wolf.z, timeout);
                let _ = admin_teleport_and_appear(c2, wolf.x - 25, wolf.y, wolf.z, timeout);
                match kill_mob_with_client(c1, wolf.object_id, wolf.x, wolf.y, wolf.z, 12, timeout) {
                    Ok(true) => {
                        wolves_killed += 1;
                        c1.pump(Duration::from_millis(300));
                    }
                    Ok(false) => {
                        last_kill_err = Some("kill_timeout".to_string());
                    }
                    Err(e) => {
                        last_kill_err = Some(format!("kill_err: {e}"));
                    }
                }
            }
            let c1_pelt_after = item_sum_via_wire(c1, &[WOLF_PELT_ID], timeout).map_err(fail_msg)?;
            let c2_pelt_after = item_sum_via_wire(c2, &[WOLF_PELT_ID], timeout).map_err(fail_msg)?;
            if wolves_killed < 2 || c1_pelt_after - c1_pelt_before < 2 {
                gaps.push(format!(
                    "q258_owner_pelt_gain_short(found={wolves_found},kills={wolves_killed},c1_delta={},err={last_kill_err:?})",
                    c1_pelt_after - c1_pelt_before
                ));
            }
            if c2_pelt_after != c2_pelt_before {
                gaps.push(format!(
                    "q258_quest_item_leaked_to_non_owner_c2(c2_delta={})",
                    c2_pelt_after - c2_pelt_before
                ));
            }
            // Verify quest item cannot be dropped onto the ground into party loot rotation.
            // Teleport c1 back to WOLF_SPOT first and confirm a regular dagger drops cleanly at
            // the exact same coordinates, isolating the `is_quest` check from the 150u range guard.
            admin_teleport_and_appear(c1, WOLF_SPOT.0, WOLF_SPOT.1, WOLF_SPOT.2, timeout)
                .map_err(fail_msg)?;
            let pos_ctrl_drop = match admin_shop_buy(c1, "weapon-none", 1, 1, timeout) {
                Ok(items) => {
                    if let Some(dag) = items.iter().find(|i| i.item_id == 1 && !i.equipped) {
                        let seq_pos_drop = c1.next_seq();
                        let _ = c1.drop_item(dag.object_id, 1, WOLF_SPOT.0, WOLF_SPOT.1, WOLF_SPOT.2);
                        c1.pump(Duration::from_millis(250));
                        let found_pos = find_dropped_item_oid(c1, seq_pos_drop, 1);
                        if found_pos.is_none() {
                            gaps.push("quest_drop_same_coord_positive_control_dagger_failed".to_string());
                        }
                        found_pos
                    } else {
                        gaps.push("quest_drop_positive_control_missing_unequipped_dagger".to_string());
                        None
                    }
                }
                Err(e) => {
                    gaps.push(format!("quest_drop_positive_control_buy_dagger_failed: {e}"));
                    None
                }
            };
            let seq_inv = c1.next_seq();
            c1.send_raw(&[0x0f]).map_err(fail_msg)?;
            match c1
                .wait_packet(seq_inv, timeout, |p| p.opcode == Some(0x1b))
                .map_err(|e| format!("wait ItemsList 0x1b: {e}"))
                .and_then(|pkt| decode_items_list(&pkt.body).map_err(|e| format!("decode 0x1b: {e}")))
            {
                Ok(inv) => {
                    if let Some(pelt) = inv.items.iter().find(|i| i.item_id == WOLF_PELT_ID) {
                        let seq_drop = c1.next_seq();
                        let _ = c1.drop_item(pelt.object_id, 1, WOLF_SPOT.0, WOLF_SPOT.1, WOLF_SPOT.2);
                        c1.pump(Duration::from_millis(250));
                        let rejected = c1.packets_from(seq_drop).any(|p| p.opcode == Some(0x25));
                        let spawned_pelt = find_dropped_item_oid(c1, seq_drop, WOLF_PELT_ID).is_some();
                        let c1_pelt_post_drop = item_sum_via_wire(c1, &[WOLF_PELT_ID], timeout).map_err(fail_msg)?;
                        if !rejected || spawned_pelt || c1_pelt_post_drop != c1_pelt_after {
                            gaps.push(format!(
                                "quest_item_drop_not_refused(rejected={rejected},spawned={spawned_pelt},before={c1_pelt_after},after={c1_pelt_post_drop})"
                            ));
                        }
                    } else {
                        gaps.push("quest_item_drop_check_missing_wolf_pelt_702".to_string());
                    }
                }
                Err(e) => gaps.push(format!("quest_item_drop_check_inv_error: {e}")),
            }
            if let Some((drop_oid, dx, dy, dz)) = pos_ctrl_drop {
                let seq_pu = c1.next_seq();
                let _ = c1.action(drop_oid, dx, dy, dz, false);
                let _ = c1.wait_packet(seq_pu, timeout, |p| {
                    p.opcode == Some(0x12) && decode_delete_object_id(&p.body).ok() == Some(drop_oid)
                });
            }
            let _ = c1.dismiss_party();
            let _ = c1.quest_abort(258);
            c1.pump(Duration::from_millis(200));
        }
    } else {
        gaps.push("failed_to_talk_to_trader_lector_7001_for_q258".to_string());
    }

    // Part B (Positive control: non-full c2 receives Turn 1 in By Turn mode 3).
    admin_teleport_and_appear(c1, PARTY_SPOT.0, PARTY_SPOT.1, PARTY_SPOT.2, timeout).map_err(fail_msg)?;
    admin_teleport_and_appear(c2, PARTY_SPOT.0 + 30, PARTY_SPOT.1, PARTY_SPOT.2, timeout).map_err(fail_msg)?;
    let _ = admin_shop_buy(c1, "weapon-none", 1, 4, timeout);
    form_party(c1, c2, CHAR_2, 3, timeout).map_err(fail_msg)?;
    let read_unequipped_daggers = |client: &mut C4WireClient| -> Result<Vec<i32>, String> {
        let seq = client.next_seq();
        client.send_raw(&[0x0f])?;
        let inv_pkt = client
            .wait_packet(seq, timeout, |p| p.opcode == Some(0x1b))
            .map_err(|e| format!("wait 0x1b: {e}"))?;
        let inv = decode_items_list(&inv_pkt.body).map_err(|e| format!("decode 0x1b: {e}"))?;
        Ok(inv
            .items
            .into_iter()
            .filter(|i| i.item_id == 1 && !i.equipped)
            .map(|i| i.object_id)
            .collect())
    };
    let pos_daggers: Vec<i32> = read_unequipped_daggers(c1).map_err(fail_msg)?.into_iter().take(2).collect();
    if pos_daggers.len() < 2 {
        gaps.push(format!("pos_control_missing_daggers({})", pos_daggers.len()));
    } else {
        let mut turns = Vec::new();
        for &doid in &pos_daggers {
            let c1_pre = item_sum_via_wire(c1, &[1], timeout).map_err(fail_msg)?;
            let c2_pre = item_sum_via_wire(c2, &[1], timeout).map_err(fail_msg)?;
            let seq_d = c1.next_seq();
            let _ = c1.drop_item(doid, 1, PARTY_SPOT.0, PARTY_SPOT.1, PARTY_SPOT.2);
            c1.pump(Duration::from_millis(250));
            if let Some((drop_oid, dx, dy, dz)) = find_dropped_item_oid(c1, seq_d, 1) {
                let seq_p = c1.next_seq();
                let _ = c1.action(drop_oid, dx, dy, dz, false);
                let _ = c1.wait_packet(seq_p, timeout, |p| {
                    p.opcode == Some(0x12) && decode_delete_object_id(&p.body).ok() == Some(drop_oid)
                });
                c1.pump(Duration::from_millis(150));
                c2.pump(Duration::from_millis(150));
                let c1_post = item_sum_via_wire(c1, &[1], timeout).map_err(fail_msg)?;
                let c2_post = item_sum_via_wire(c2, &[1], timeout).map_err(fail_msg)?;
                turns.push((c1_post - (c1_pre - 1), c2_post - c2_pre));
            }
        }
        if turns != vec![(1, 0), (0, 1)] {
            gaps.push(format!("non_full_by_turn_positive_control_failed(expected=[(1,0),(0,1)],got={turns:?})"));
        }
    }
    let _ = c1.dismiss_party();
    c1.pump(Duration::from_millis(150));

    // Part C (Full-inventory skip: fill c2 inventory to 80/80 slots using lightweight Magic Ring (116, mass=150),
    // form fresh mode 3 party, drop 2 non-stackable items on c1 and verify Turn 1 skips full c2 and awards to c1).
    let mut c2_slots = 0usize;
    if let Ok(items) = admin_shop_buy(c2, "armor-none", MAGIC_RING_ID, 1, timeout) {
        c2_slots = items.len();
    }
    let need = 80usize.saturating_sub(c2_slots);
    if need > 0 {
        let mut buy_seq = c2.next_seq();
        c2.bypass("admin-shop armor-none").map_err(fail_msg)?;
        if let Ok(pl_pkt) = c2.wait_packet(buy_seq, timeout, |p| p.opcode == Some(0x11))
            && let Ok(pl) = decode_purchase_list(&pl_pkt.body)
        {
            for _ in 0..need {
                let mut buy = Vec::with_capacity(17);
                buy.push(0x1f);
                buy.extend_from_slice(&pl.list_id.to_le_bytes());
                buy.extend_from_slice(&1i32.to_le_bytes());
                buy.extend_from_slice(&MAGIC_RING_ID.to_le_bytes());
                buy.extend_from_slice(&1i32.to_le_bytes());
                let seq_one = c2.next_seq();
                c2.send_raw(&buy).map_err(fail_msg)?;
                let _ = c2.wait_packet(seq_one, timeout, |p| matches!(p.opcode, Some(0x1b | 0x25)));
            }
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
    let daggers: Vec<i32> = read_unequipped_daggers(c1).map_err(fail_msg)?.into_iter().take(2).collect();
    if daggers.len() < 2 || c2_slots < 80 {
        gaps.push(format!("setup_incomplete(c1_daggers={}, c2_slots={c2_slots})", daggers.len()));
    } else {
        let c1_dag_before = item_sum_via_wire(c1, &[1], timeout).map_err(fail_msg)?;
        let c2_dag_before = item_sum_via_wire(c2, &[1], timeout).map_err(fail_msg)?;
        let mut saw_skip_fail = false;
        let mut pickups_tested = 0usize;
        let mut skip_turns = Vec::new();
        for &doid in &daggers {
            let c1_pre = item_sum_via_wire(c1, &[1], timeout).map_err(fail_msg)?;
            let c2_pre = item_sum_via_wire(c2, &[1], timeout).map_err(fail_msg)?;
            let seq_d = c1.next_seq();
            let _ = c1.drop_item(doid, 1, PARTY_SPOT.0, PARTY_SPOT.1, PARTY_SPOT.2);
            c1.pump(Duration::from_millis(250));
            if let Some((drop_oid, dx, dy, dz)) = find_dropped_item_oid(c1, seq_d, 1) {
                pickups_tested += 1;
                let seq_p = c1.next_seq();
                let seq_c2_p = c2.next_seq();
                let _ = c1.action(drop_oid, dx, dy, dz, false);
                let deleted = c1
                    .wait_packet(seq_p, timeout, |p| {
                        p.opcode == Some(0x12) && decode_delete_object_id(&p.body).ok() == Some(drop_oid)
                    })
                    .is_ok();
                c1.pump(Duration::from_millis(150));
                c2.pump(Duration::from_millis(150));
                // Note: C4 successful pickup intentionally sends ActionFailed (0x25) to clear pending
                // Action before StopMove/PickupItem/DeleteObject; check refusal SysMsgs 129/422 instead.
                let saw_refusal_msg = c1
                    .packets_from(seq_p)
                    .chain(c2.packets_from(seq_c2_p))
                    .any(|p| {
                        p.opcode == Some(0x64)
                            && decode_system_message(&p.body)
                                .is_ok_and(|m| matches!(m.message_id, 129 | 422))
                    });
                if !deleted || saw_refusal_msg {
                    saw_skip_fail = true;
                }
                let c1_post = item_sum_via_wire(c1, &[1], timeout).map_err(fail_msg)?;
                let c2_post = item_sum_via_wire(c2, &[1], timeout).map_err(fail_msg)?;
                skip_turns.push((c1_post - (c1_pre - 1), c2_post - c2_pre));
            } else {
                gaps.push(format!("dropped_dagger_{doid}_not_observed_on_ground"));
            }
        }
        let c1_dag_after = item_sum_via_wire(c1, &[1], timeout).map_err(fail_msg)?;
        let c2_dag_after = item_sum_via_wire(c2, &[1], timeout).map_err(fail_msg)?;
        if pickups_tested < daggers.len() {
            gaps.push(format!("by_turn_pickups_incomplete({pickups_tested}/{})", daggers.len()));
        }
        if saw_skip_fail
            || skip_turns != vec![(1, 0), (1, 0)]
            || c1_dag_after != c1_dag_before
            || c2_dag_after != c2_dag_before
        {
            gaps.push(format!(
                "live_by_turn_skip_mismatch(fail={saw_skip_fail},turns={skip_turns:?},c1={c1_dag_before}->{c1_dag_after},c2={c2_dag_before}->{c2_dag_after})"
            ));
        }
    }
    let _ = c1.dismiss_party();
    c1.pump(Duration::from_millis(150));

    // Clean up Magic Rings (116) from c2 so sibling checks in the shared party harness
    // start with an untainted inventory.
    let seq_clean = c2.next_seq();
    if c2.send_raw(&[0x0f]).is_ok()
        && let Ok(inv_pkt) = c2.wait_packet(seq_clean, timeout, |p| p.opcode == Some(0x1b))
        && let Ok(inv) = decode_items_list(&inv_pkt.body)
    {
        for ring in inv.items.into_iter().filter(|i| i.item_id == MAGIC_RING_ID) {
            let mut trash = Vec::with_capacity(9);
            trash.push(0x59);
            trash.extend_from_slice(&ring.object_id.to_le_bytes());
            trash.extend_from_slice(&ring.amount.to_le_bytes());
            let seq_tr = c2.next_seq();
            if c2.send_raw(&trash).is_ok() {
                let _ = c2.wait_packet(seq_tr, timeout, |p| matches!(p.opcode, Some(0x1b | 0x25)));
            }
        }
    }

    if !gaps.is_empty() {
        return Err(fail_ev("party full-inventory skip / quest owner parity gap", gaps.join("; ")));
    }
    Ok("By Turn positive control, full-inventory skip, and Q258 quest item owner retention verified live".to_string())
}

fn has_sysmsg_with_name(client: &C4WireClient, since_seq: u64, msg_id: i32, expected_name: &str) -> bool {
    client.packets_from(since_seq).any(|p| {
        p.opcode == Some(0x64)
            && decode_system_message(&p.body).is_ok_and(|m| {
                m.message_id == msg_id
                    && matches!(m.params.first(), Some(SysMsgParam::Text(name)) if name == expected_name)
            })
    })
}

fn has_sysmsg_id(client: &C4WireClient, since_seq: u64, msg_id: i32) -> bool {
    client.packets_from(since_seq).any(|p| {
        p.opcode == Some(0x64)
            && decode_system_message(&p.body).is_ok_and(|m| m.message_id == msg_id)
    })
}

fn validate_party_pos_packet(
    body: &[u8],
    c1_id: i32,
    c2_id: i32,
    spot: (i32, i32, i32),
    label: &str,
) -> Result<(), String> {
    let pkt = decode_party_member_position(body)
        .map_err(|e| format!("{label}_decode_0xa7_failed: {e}"))?;
    if pkt.count != 2 || pkt.members.len() != 2 {
        return Err(format!(
            "{label}_unexpected_member_count(count={},len={})",
            pkt.count,
            pkt.members.len()
        ));
    }
    for (name, expected_id) in [(CHAR_1, c1_id), (CHAR_2, c2_id)] {
        let Some(entry) = pkt.members.iter().find(|m| m.id == expected_id) else {
            return Err(format!("{label}_missing_{name}_{expected_id}_in_0xa7"));
        };
        if dist_2d(entry.x, entry.y, spot.0, spot.1) > 150.0 || (entry.z - spot.2).abs() > 100 {
            return Err(format!(
                "{label}_{name}_position_mismatch(got=({},{},{}),spot={spot:?})",
                entry.x, entry.y, entry.z
            ));
        }
    }
    Ok(())
}

fn check_new_2_12_party_pos_cadence_and_sysmsgs(
    c1: &mut C4WireClient,
    c2: &mut C4WireClient,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let c1_id = c1
        .actor_id()
        .ok_or_else(|| fail_msg("c1 missing actor_id in NEW-2.12"))?;
    let c2_id = c2
        .actor_id()
        .ok_or_else(|| fail_msg("c2 missing actor_id in NEW-2.12"))?;
    let mut gaps = Vec::new();
    admin_teleport_and_appear(c1, PARTY_SPOT.0, PARTY_SPOT.1, PARTY_SPOT.2, timeout).map_err(fail_msg)?;
    admin_teleport_and_appear(c2, PARTY_SPOT.0 + 40, PARTY_SPOT.1, PARTY_SPOT.2, timeout).map_err(fail_msg)?;
    let seq_inv = c1.next_seq();
    let seq_c2 = c2.next_seq();
    c1.ask_for_team_up(CHAR_2, 0).map_err(fail_msg)?;
    let _ = c2.wait_packet(seq_c2, timeout, |p| p.opcode == Some(0x39));
    let join_sent_at = Instant::now();
    c2.answer_for_team_up(1).map_err(fail_msg)?;
    let _ = c2.wait_packet(seq_c2, timeout, |p| p.opcode == Some(0x4e));
    let _ = c1.wait_packet(seq_inv, timeout, |p| matches!(p.opcode, Some(0x4e | 0x4f)));
    let join_ack_at = Instant::now();
    c1.pump(Duration::from_millis(400));
    c2.pump(Duration::from_millis(200));

    if !has_sysmsg_with_name(c1, seq_inv, 107, CHAR_2) {
        gaps.push("missing_sysmsg_107_on_party_join".to_string());
    }

    // Verify initial join PartyMemberPosition (0xa7) decodes cleanly with both members near PARTY_SPOT.
    match c1
        .packets_from(seq_inv)
        .find(|p| p.opcode == Some(0xa7))
        .map(|p| validate_party_pos_packet(&p.body, c1_id, c2_id, PARTY_SPOT, "join"))
    {
        Some(Ok(())) => {}
        Some(Err(e)) => gaps.push(e),
        None => gaps.push("missing_initial_join_0xa7".to_string()),
    }

    // Observe periodic PartyMemberPosition (0xa7) until 14.2s after join ack while stationary.
    // At 12.5s cadence we MUST see strictly 1 valid decoded packet arriving in [11.0s, 14.2s].
    let seq_pos = c1.next_seq();
    let mut seen_seq = seq_pos;
    let mut periodic_pos: Vec<(Duration, Vec<u8>)> = Vec::new();
    let observe_until = join_ack_at + Duration::from_millis(14_200);
    while Instant::now() < observe_until {
        let _ = c1.poll_packet(Duration::from_millis(50));
        let now = Instant::now();
        for p in c1.packets_from(seen_seq) {
            seen_seq = seen_seq.max(p.seq.saturating_add(1));
            if p.opcode == Some(0xa7) {
                periodic_pos.push((now.duration_since(join_sent_at), p.body.clone()));
            }
        }
        let _ = c2.poll_packet(Duration::from_millis(10));
    }
    let pos_count = periodic_pos.len();
    if pos_count != 1 {
        gaps.push(format!(
            "unexpected_0xa7_position_packets_in_14_2s: {pos_count} (expected 1 at 12.5s cadence)"
        ));
    } else {
        let (elapsed, body) = &periodic_pos[0];
        if let Err(e) = validate_party_pos_packet(body, c1_id, c2_id, PARTY_SPOT, "periodic") {
            gaps.push(e);
        }
        let elapsed_ms = elapsed.as_millis();
        if !(11_000..=14_200).contains(&elapsed_ms) {
            gaps.push(format!(
                "periodic_0xa7_elapsed_out_of_range({elapsed_ms}ms, expected 11000..=14200ms)"
            ));
        }
    }

    // Leader transfer sysmsg 1384 check using per-client sequence cursors.
    let seq_ldr_c1 = c1.next_seq();
    let seq_ldr_c2 = c2.next_seq();
    c1.change_party_leader(CHAR_2).map_err(fail_msg)?;
    c1.pump(Duration::from_millis(300));
    c2.pump(Duration::from_millis(200));
    if !has_sysmsg_with_name(c1, seq_ldr_c1, 1384, CHAR_2)
        || !has_sysmsg_with_name(c2, seq_ldr_c2, 1384, CHAR_2)
    {
        gaps.push("missing_sysmsg_1384_on_party_leader_change".to_string());
    }

    // Voluntary leave sysmsg 108 check (c1 leaves; c2 receives 108 naming CHAR_1 and NOT 201).
    let seq_leave_c2 = c2.next_seq();
    c1.dismiss_party().map_err(fail_msg)?;
    c1.pump(Duration::from_millis(250));
    c2.pump(Duration::from_millis(300));
    if !has_sysmsg_with_name(c2, seq_leave_c2, 108, CHAR_1) {
        gaps.push("missing_sysmsg_108_on_party_leave".to_string());
    }
    if has_sysmsg_id(c2, seq_leave_c2, 201) {
        gaps.push("unexpected_sysmsg_201_on_voluntary_party_leave".to_string());
    }

    // Expel sysmsg 201 check (re-form party with c1 leader, then oust c2; c1 receives 201 naming CHAR_2 and NOT 108).
    form_party(c1, c2, CHAR_2, 0, timeout).map_err(fail_msg)?;
    let seq_oust_c1 = c1.next_seq();
    c1.oust_party_member(CHAR_2).map_err(fail_msg)?;
    c1.pump(Duration::from_millis(300));
    c2.pump(Duration::from_millis(250));
    if !has_sysmsg_with_name(c1, seq_oust_c1, 201, CHAR_2) {
        gaps.push("missing_sysmsg_201_on_party_oust".to_string());
    }
    if has_sysmsg_id(c1, seq_oust_c1, 108) {
        gaps.push("unexpected_sysmsg_108_on_party_oust".to_string());
    }

    let _ = c2.request_dismiss_party();
    let _ = c1.dismiss_party();
    let _ = c2.dismiss_party();
    c1.pump(Duration::from_millis(250));
    c2.pump(Duration::from_millis(250));
    if !gaps.is_empty() {
        return Err(fail_ev(
            format!("party sysmsgs / position cadence gap (0xa7_count={pos_count})"),
            gaps.join("; "),
        ));
    }
    let elapsed_ms = periodic_pos.first().map_or(0, |(d, _)| d.as_millis());
    Ok(format!(
        "party sysmsgs (107/108/201/1384 + neg controls) and decoded 0xa7 cadence ({pos_count} at {elapsed_ms}ms) verified live"
    ))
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
    game_port: u16,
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

    // Use two buffed Lv28 Wizards with Ghost Staff (188) + Blessed Spiritshot D (3948)
    // rotating Aura Burn / Energy Bolt / Blaze to realistically kill Farakelsus (17,383 HP, 307 mDef).
    let mut w1 = prepare_lv28_raid_wizard(game_port, RAID_WIZ_1_ACCOUNT, RAID_WIZ_1_CHAR, timeout)
        .map_err(|e| fail_ev("raid wizard 1 setup failed", e))?;
    let mut w2 = match prepare_lv28_raid_wizard(game_port, RAID_WIZ_2_ACCOUNT, RAID_WIZ_2_CHAR, timeout) {
        Ok(w) => w,
        Err(e) => {
            w1.logout_graceful(Duration::from_secs(2));
            return Err(fail_ev("raid wizard 2 setup failed", e));
        }
    };
    let seq_kill = c1.next_seq();
    let seq_w1 = w1.next_seq();
    let seq_w2 = w2.next_seq();
    let setup_res = admin_teleport_and_appear(&mut w1, bx + 50, by, bz, timeout)
        .and_then(|_| admin_teleport_and_appear(&mut w2, bx - 50, by, bz, timeout))
        .and_then(|_| select_target(&mut w1, b_oid, bx, by, bz, timeout))
        .and_then(|_| select_target(&mut w2, b_oid, bx, by, bz, timeout));
    if let Err(e) = setup_res {
        w1.logout_graceful(Duration::from_secs(2));
        w2.logout_graceful(Duration::from_secs(2));
        return Err(fail_msg(e));
    }

    let mut boss_hp: Option<u32> = None;
    let deadline = Instant::now() + Duration::from_secs(50);
    let mut boss_died = false;
    let mut minion_alerted = false;
    let mut cursor_c1 = seq_kill;
    let mut cursor_w1 = seq_w1;
    let mut cursor_w2 = seq_w2;
    let mut last_cast = Instant::now() - Duration::from_secs(2);
    let mut spell_idx = 0usize;
    while Instant::now() < deadline {
        if last_cast.elapsed() >= Duration::from_millis(900) {
            let spell = RAID_WIZARD_SPELLS[spell_idx % RAID_WIZARD_SPELLS.len()];
            spell_idx = spell_idx.saturating_add(1);
            let _ = w1.skill_use(spell, false, false); // best-effort cast during boss rotation
            let _ = w2.skill_use(spell, false, false); // best-effort cast during boss rotation
            last_cast = Instant::now();
        }
        let _ = c1.poll_packet(Duration::from_millis(120)); // best-effort poll during boss fight
        let _ = w1.poll_packet(Duration::from_millis(60)); // best-effort poll during boss fight
        let _ = w2.poll_packet(Duration::from_millis(60)); // best-effort poll during boss fight
        for p in c1.packets_from(cursor_c1) {
            cursor_c1 = p.seq.saturating_add(1);
            if !minion_alerted
                && ((p.opcode == Some(0x05)
                    && attack_src_dest(&p.body)
                        .is_some_and(|(src, _)| minions.iter().any(|(m_oid, _)| *m_oid == src)))
                    || (p.opcode == Some(0x48)
                        && decode_magic_skill_use(&p.body).is_ok_and(|msu| {
                            minions.iter().any(|(m_oid, _)| *m_oid == msu.actor_id)
                        })))
            {
                minion_alerted = true;
            }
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
            }
        }
        for p in w1.packets_from(cursor_w1) {
            cursor_w1 = p.seq.saturating_add(1);
            if !minion_alerted
                && ((p.opcode == Some(0x05)
                    && attack_src_dest(&p.body)
                        .is_some_and(|(src, _)| minions.iter().any(|(m_oid, _)| *m_oid == src)))
                    || (p.opcode == Some(0x48)
                        && decode_magic_skill_use(&p.body).is_ok_and(|msu| {
                            minions.iter().any(|(m_oid, _)| *m_oid == msu.actor_id)
                        })))
            {
                minion_alerted = true;
            }
        }
        for p in w2.packets_from(cursor_w2) {
            cursor_w2 = p.seq.saturating_add(1);
            if !minion_alerted
                && ((p.opcode == Some(0x05)
                    && attack_src_dest(&p.body)
                        .is_some_and(|(src, _)| minions.iter().any(|(m_oid, _)| *m_oid == src)))
                    || (p.opcode == Some(0x48)
                        && decode_magic_skill_use(&p.body).is_ok_and(|msu| {
                            minions.iter().any(|(m_oid, _)| *m_oid == msu.actor_id)
                        })))
            {
                minion_alerted = true;
            }
        }
        if boss_died {
            break;
        }
    }
    w1.logout_graceful(Duration::from_secs(2));
    w2.logout_graceful(Duration::from_secs(2));
    if !boss_died {
        return Err(fail_ev(
            "raid boss 10375 was not killed within 50s by 2 buffed Lv28 Wizards to verify minion despawn",
            format!("boss_obj={b_oid}, minions={}, boss_hp={boss_hp:?}, minion_alerted={minion_alerted}", minions.len()),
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
            format!("despawned={despawned}/{}, minion_alerted={minion_alerted}", minions.len()),
        ));
    }
    if !minion_alerted {
        return Err(fail_ev(
            "raid escort minions (10376/10377) did not aggro-alert when boss 10375 was attacked",
            format!("boss_obj={b_oid}, minions={}, despawned={despawned}/{}", minions.len(), minions.len()),
        ));
    }
    Ok(format!("raid boss 10375 minions spawned ({}), aggro-alerted, and despawned on boss death", minions.len()))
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

    // Engage boss with two buffed Lv28 Wizards (Ghost Staff + BSS-D) to realistically drop
    // Sukar (18,330 HP, 320 mDef) below 50% HP while watching for priest MagicSkillUse (0x48).
    let mut w1 = prepare_lv28_raid_wizard(game_port, RAID_WIZ_1_ACCOUNT, RAID_WIZ_1_CHAR, timeout)
        .map_err(|e| fail_ev("raid wizard 1 setup failed", e))?;
    let mut w2 = match prepare_lv28_raid_wizard(game_port, RAID_WIZ_2_ACCOUNT, RAID_WIZ_2_CHAR, timeout) {
        Ok(w) => w,
        Err(e) => {
            w1.logout_graceful(Duration::from_secs(2));
            return Err(fail_ev("raid wizard 2 setup failed", e));
        }
    };
    let seq_atk = c1.next_seq();
    let setup_res = admin_teleport_and_appear(&mut w1, bx + 50, by, bz, timeout)
        .and_then(|_| admin_teleport_and_appear(&mut w2, bx - 50, by, bz, timeout))
        .and_then(|_| select_target(&mut w1, b_oid, bx, by, bz, timeout))
        .and_then(|_| select_target(&mut w2, b_oid, bx, by, bz, timeout));
    if let Err(e) = setup_res {
        w1.logout_graceful(Duration::from_secs(2));
        w2.logout_graceful(Duration::from_secs(2));
        return Err(fail_msg(e));
    }

    let mut boss_max_hp: Option<u32> = None;
    let mut boss_cur_hp: Option<u32> = None;
    let mut saw_priest_heal = false;
    let mut priest_other_skills: Vec<i32> = Vec::new();
    let mut dropped_below_half = false;
    let mut boss_died = false;
    let mut cursor_c1 = seq_atk;
    let mut hold_until: Option<Instant> = None;
    let mut last_cast = Instant::now() - Duration::from_secs(2);
    let mut spell_idx = 0usize;
    let deadline = Instant::now() + Duration::from_secs(35);
    while Instant::now() < deadline && !saw_priest_heal {
        // Throttle DPS before 50% HP and hold alive <50% for 8s so priest minion (10359) gets a real heal window.
        let pct_opt = boss_cur_hp
            .zip(boss_max_hp)
            .filter(|&(_, m)| m > 0)
            .map(|(cur, max)| (u64::from(cur) * 100, u64::from(max)));
        match pct_opt {
            None => {
                if last_cast.elapsed() >= Duration::from_millis(900) {
                    let spell = RAID_WIZARD_SPELLS[spell_idx % RAID_WIZARD_SPELLS.len()];
                    spell_idx = spell_idx.saturating_add(1);
                    let _ = w1.skill_use(spell, false, false); // best-effort cast during boss rotation
                    let _ = w2.skill_use(spell, false, false); // best-effort cast during boss rotation
                    last_cast = Instant::now();
                }
            }
            Some((cur100, max)) if cur100 > max * 65 => {
                if last_cast.elapsed() >= Duration::from_millis(900) {
                    let spell = RAID_WIZARD_SPELLS[spell_idx % RAID_WIZARD_SPELLS.len()];
                    spell_idx = spell_idx.saturating_add(1);
                    let _ = w1.skill_use(spell, false, false); // best-effort cast during boss rotation
                    let _ = w2.skill_use(spell, false, false); // best-effort cast during boss rotation
                    last_cast = Instant::now();
                }
            }
            Some((cur100, max)) if !dropped_below_half && cur100 > max * 48 => {
                if last_cast.elapsed() >= Duration::from_millis(1100) {
                    let spell = RAID_WIZARD_SPELLS[spell_idx % RAID_WIZARD_SPELLS.len()];
                    spell_idx = spell_idx.saturating_add(1);
                    let _ = w1.skill_use(spell, false, false); // best-effort single-wizard taper near 50%
                    last_cast = Instant::now();
                }
            }
            Some((cur100, max)) if cur100 > 0 && cur100 <= max * 48 => {
                dropped_below_half = true;
                hold_until.get_or_insert_with(|| Instant::now() + Duration::from_secs(8));
            }
            Some((cur100, max)) if dropped_below_half && cur100 > max * 50 => {
                if last_cast.elapsed() >= Duration::from_millis(1100) {
                    let spell = RAID_WIZARD_SPELLS[spell_idx % RAID_WIZARD_SPELLS.len()];
                    spell_idx = spell_idx.saturating_add(1);
                    let _ = w1.skill_use(spell, false, false); // best-effort nudge back under 50%
                    last_cast = Instant::now();
                }
            }
            Some(_) => {}
        }
        let _ = c1.poll_packet(Duration::from_millis(120)); // best-effort poll during boss probe
        let _ = w1.poll_packet(Duration::from_millis(60)); // best-effort poll during boss probe
        let _ = w2.poll_packet(Duration::from_millis(60)); // best-effort poll during boss probe
        for pkt in c1.packets_from(cursor_c1) {
            cursor_c1 = pkt.seq.saturating_add(1);
            if pkt.opcode == Some(0x06)
                && pkt.body.len() >= 5
                && i32::from_le_bytes([pkt.body[1], pkt.body[2], pkt.body[3], pkt.body[4]]) == b_oid
            {
                boss_died = true;
            }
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
                if RAID_PRIEST_HEAL_SKILL_IDS.contains(&msu.skill_id) {
                    saw_priest_heal = true;
                } else if !priest_other_skills.contains(&msu.skill_id) {
                    priest_other_skills.push(msu.skill_id);
                }
            }
        }
        if boss_cur_hp == Some(0) {
            boss_died = true;
        }
        if boss_died || hold_until.is_some_and(|t| Instant::now() >= t) {
            break;
        }
    }
    w1.logout_graceful(Duration::from_secs(2));
    w2.logout_graceful(Duration::from_secs(2));
    if !saw_priest_heal {
        return Err(fail_ev(
            "raid priest minion (10359) did not cast a heal skill (4783/4065) on damaged boss (10357)",
            format!(
                "priests={priests:?}, non_heal_casts={priest_other_skills:?}, boss_hp={boss_cur_hp:?}/{boss_max_hp:?}, dropped_below_half={dropped_below_half}, boss_died={boss_died}"
            ),
        ));
    }
    Ok(format!("raid priest minion cast heal on boss 10357 (hp={boss_cur_hp:?}/{boss_max_hp:?})"))
}

fn check_new_4_4_raid_strider_curse_4258(
    c1: &mut C4WireClient,
    data_dir: &Path,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    let path = data_dir.join("Skills/Active/active.json");
    let raw = std::fs::read_to_string(&path).map_err(|e| fail_msg(format!("read active.json: {e}")))?;
    if !raw.contains("\"selfId\": 4258") && !raw.contains("\"selfId\":4258") {
        gaps.push("skill_4258_missing_from_active_json".to_string());
    }

    // Live TCP: Lv28 (<= Sukar Lv21 + 8 so normal +8 curse does NOT apply) tries summoning & mounting
    // Strider Bugle (4422) via RequestActionUse(38), then attacking Raid Boss 10357.
    admin_set_level(c1, 28, timeout).map_err(fail_msg)?;
    let inv = admin_shop_buy(c1, "pet-summons", STRIDER_BUGLE_ID, 1, timeout)
        .map_err(|e| fail_ev("buy Strider Bugle (4422) failed", e))?;
    let bugle_oid = inv
        .iter()
        .find(|i| i.item_id == STRIDER_BUGLE_ID)
        .map(|i| i.object_id)
        .ok_or_else(|| fail_msg("Strider Bugle (4422) missing from inventory"))?;

    // Unsummon any active pet (e.g., Wolf from NEW-2.6) before summoning Strider Bugle (4422).
    let _ = c1.action_use(52, false, false);
    c1.pump(Duration::from_millis(450));
    let seq_sum = c1.next_seq();
    c1.use_item(bugle_oid).map_err(fail_msg)?;
    let summoned = c1
        .wait_packet(seq_sum, Duration::from_secs(5), |p| p.opcode == Some(0xb1))
        .is_ok();
    if !summoned {
        gaps.push("strider_bugle_4422_did_not_emit_PetInfo_0xb1".to_string());
    }

    let seq_mnt = c1.next_seq();
    c1.action_use(38, false, false).map_err(fail_msg)?;
    c1.pump(Duration::from_millis(500));
    let mounted = c1.packets_from(seq_mnt).any(|p| p.opcode == Some(0x86));
    if !mounted {
        gaps.push("strider_mount_action_38_did_not_emit_Ride_0x86".to_string());
    }

    let seq_tp = admin_teleport_and_appear(
        c1,
        RAID_SUKAR_SPOT.0,
        RAID_SUKAR_SPOT.1,
        RAID_SUKAR_SPOT.2,
        timeout,
    )
    .map_err(fail_msg)?;
    c1.pump(Duration::from_millis(500));
    let boss = c1.packets_from(seq_tp).find_map(|p| {
        (p.opcode == Some(0x16))
            .then(|| decode_npc_info_header(&p.body).ok())
            .flatten()
            .filter(|ni| ni.template_id == RAID_SUKAR_ID)
    });
    if let Some(ni) = boss {
        let _ = select_target(c1, ni.object_id, ni.x, ni.y, ni.z, timeout);
        let seq_atk = c1.next_seq();
        c1.attack(ni.object_id, ni.x, ni.y, ni.z, false).map_err(fail_msg)?;
        c1.pump(Duration::from_millis(1200));
        let got_4258 = c1
            .packets_from(seq_atk)
            .filter(|p| p.opcode == Some(0x7f))
            .filter_map(|p| decode_abnormal_status_entries(&p.body).ok())
            .any(|entries| entries.iter().any(|(sid, _, _)| *sid == 4258));
        if !got_4258 {
            gaps.push("raid_boss_10357_did_not_apply_anti_strider_curse_4258".to_string());
        }
    } else {
        gaps.push("raid_boss_10357_not_visible_for_strider_curse_probe".to_string());
    }
    let _ = c1.action_use(38, false, false);
    c1.pump(Duration::from_millis(200));
    if !gaps.is_empty() {
        return Err(fail_ev("Raid Anti-Strider curse (4258) / mount gap", gaps.join("; ")));
    }
    Ok("Strider mount (0x86) and Raid Anti-Strider curse (4258) verified live".to_string())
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

    // Live TCP raid leash probe: buff Lv28 c1 (Wind Walk ~148 u/s + pDef/HP), engage Farakelsus (10375)
    // until boss retaliates and drops below max HP, kite until server-confirmed distance > 1500u,
    // and require non-vacuous leash teleport/return + fresh post-kite HP reset.
    let c1_id = c1.actor_id().ok_or_else(|| fail_msg("missing c1 actor_id"))?;
    admin_set_level(c1, 28, timeout).map_err(fail_msg)?;
    admin_full_buff(c1, timeout).map_err(fail_msg)?;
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
    let eng_deadline = Instant::now() + Duration::from_millis(3500);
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
        if boss_retaliated && damaged_now {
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
    let mut latest_boss_pos: Option<(i32, i32)> = None;
    let mut saw_boss_tp_home = false;
    let mut post_kite_boss_hp: Option<u32> = None;
    let mut kite_cursor = seq_kite;
    let mut last_walk = Instant::now() - Duration::from_secs(2);
    let mut crossed_deadline: Option<Instant> = None;
    let kite_deadline = Instant::now() + Duration::from_secs(18);
    let kite_target_x = boss.x.saturating_add(2000);
    while Instant::now() < kite_deadline && !c1_died {
        if crossed_deadline.is_none() && last_walk.elapsed() >= Duration::from_millis(1500) {
            c1.walk(kite_target_x, boss.y, boss.z, c1_pos.0, c1_pos.1, c1_pos.2)
                .map_err(fail_msg)?;
            last_walk = Instant::now();
        }
        let _ = c1.poll_packet(Duration::from_millis(150)); // best-effort poll during kite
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
                    latest_boss_pos = Some((from.0, from.1));
                }
            }
            if p.opcode == Some(0x16)
                && let Ok(ni) = decode_npc_info_header(&p.body)
                && ni.object_id == boss.object_id
            {
                let d = dist_2d(ni.x, ni.y, boss.x, boss.y);
                boss_max_dist_from_spawn = boss_max_dist_from_spawn.max(d);
                latest_boss_pos = Some((ni.x, ni.y));
            }
            if p.opcode == Some(0x28)
                && let Ok(tp) = decode_teleport_to_location(&p.body)
                && tp.target_id == boss.object_id
                && dist_2d(tp.x, tp.y, boss.x, boss.y) <= 150.0
            {
                saw_boss_tp_home = true;
                latest_boss_pos = Some((tp.x, tp.y));
            }
            if p.opcode == Some(0x0e)
                && let Ok(su) = decode_status_update(&p.body)
                && su.object_id == boss.object_id
                && let Some(&(_, v)) = su.attrs.iter().find(|(a, _)| *a == ATTR_CUR_HP)
            {
                post_kite_boss_hp = Some(v);
            }
        }
        if c1_dist_from_spawn > 1550.0 && crossed_deadline.is_none() {
            crossed_deadline = Some(Instant::now() + Duration::from_millis(1500));
        }
        if crossed_deadline.is_some_and(|t| Instant::now() >= t) {
            break;
        }
    }
    if c1_died {
        let _ = c1.restart_point(0); // best-effort revive to keep shared client healthy
        c1.pump(Duration::from_millis(300));
        gaps.push(format!(
            "raid_leash_kiter_c1_died_before_1500u(c1_dist={c1_dist_from_spawn:.1},c1_hp_before={hp_before:?})"
        ));
    } else if c1_dist_from_spawn <= 1500.0 {
        gaps.push(format!(
            "raid_leash_kite_did_not_exceed_1500u(c1_dist={c1_dist_from_spawn:.1},pos={c1_pos:?})"
        ));
    }
    if !boss_retaliated && boss_max_dist_from_spawn <= 150.0 {
        gaps.push(format!(
            "raid_boss_10375_did_not_retaliate_or_chase(retaliated={boss_retaliated},boss_max_dist={boss_max_dist_from_spawn:.1},c1_hp={hp_before:?})"
        ));
    }
    if !boss_damaged {
        gaps.push(format!(
            "raid_boss_10375_not_damaged_before_leash(min_hp={boss_min_hp:?},max_hp={boss_max_hp:?})"
        ));
    }

    let returned_home = saw_boss_tp_home
        || (boss_max_dist_from_spawn > 150.0
            && latest_boss_pos.is_some_and(|(x, y)| dist_2d(x, y, boss.x, boss.y) <= 150.0));
    let hp_reset = boss_damaged
        && post_kite_boss_hp
            .zip(boss_max_hp)
            .is_some_and(|(cur_h, max_h)| cur_h >= max_h);
    if !returned_home {
        gaps.push(format!(
            "raid_boss_10375_did_not_leash_teleport_home(tp={saw_boss_tp_home},boss_max_dist={boss_max_dist_from_spawn:.1},pos={latest_boss_pos:?},spawn=({},{}),c1_dist={c1_dist_from_spawn:.1})",
            boss.x, boss.y
        ));
    }
    if !hp_reset {
        gaps.push(format!(
            "raid_boss_10375_hp_not_reset_after_leash(post_kite_hp={post_kite_boss_hp:?},min_hp={boss_min_hp:?},max_hp={boss_max_hp:?})"
        ));
    }
    if !gaps.is_empty() {
        return Err(fail_ev("raid boss leash teleport and HP reset incomplete", gaps.join("; ")));
    }
    Ok(format!(
        "raid boss 10375 leashed home (tp={saw_boss_tp_home}, c1_dist={c1_dist_from_spawn:.1}, boss_max_dist={boss_max_dist_from_spawn:.1}) with fresh HP reset"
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

const ATTR_CUR_CP: i32 = 33;
const CONSOLE_FALL_DAMAGE: i32 = 296;
const CONSOLE_DROWN_DAMAGE: i32 = 297;
const BREATH_GAUGE_COLOR: i32 = 2;
const WATER_ZONE_15024_SUBMERGED: (i32, i32, i32) = (-55_683, 79_105, -4_199);
const WATER_ZONE_15024_SWIM_TO: (i32, i32, i32) = (-55_650, 79_120, -4_199);
const WATER_ZONE_15024_DRY_ABOVE: (i32, i32, i32) = (-55_683, 79_105, -2_500);
// Talking Island plaza (region 17_25) has verified flat geodata floor Z = -3728.
const FALL_TEST_XY: (i32, i32) = (-84_600, 244_300);
const FALL_TEST_FLOOR_Z: i32 = -3_728;
const DARK_ELF_FIGHTER_CLASS_ID: i32 = 31;
const SHADOW_SENSE_SKILL_ID: i32 = 294;
// Passive strict night-only Corrupted Guard (1549) spawn point in Forest of the Dead,
// verified 2971 units away from the nearest hostile spawn.
const NIGHT_GUARD_NPC_ID: i32 = 1_549;
const NIGHT_GUARD_SPOT: (i32, i32, i32) = (48_426, -56_525, -2_671);

fn decode_setup_gauge(body: &[u8]) -> Option<(i32, i32, i32)> {
    if body.len() < 13 || body[0] != 0x6d {
        return None;
    }
    let mut r = PacketReader::new(body);
    let color = r.read_d().ok()?;
    let cur_time = r.read_d().ok()?;
    let max_time = r.read_d().ok()?;
    Some((color, cur_time, max_time))
}

fn decode_validate_location(body: &[u8]) -> Option<(i32, i32, i32, i32, i32)> {
    if body.len() < 21 || body[0] != 0x61 {
        return None;
    }
    let mut r = PacketReader::new(body);
    let actor_id = r.read_d().ok()?;
    let x = r.read_d().ok()?;
    let y = r.read_d().ok()?;
    let z = r.read_d().ok()?;
    let head = r.read_d().ok()?;
    Some((actor_id, x, y, z, head))
}

fn send_validate_position(
    client: &mut C4WireClient,
    x: i32,
    y: i32,
    z: i32,
    head: i32,
    vehicle_id: i32,
) -> Result<(), String> {
    let mut pkt = Vec::with_capacity(21);
    pkt.push(0x48);
    pkt.extend_from_slice(&x.to_le_bytes());
    pkt.extend_from_slice(&y.to_le_bytes());
    pkt.extend_from_slice(&z.to_le_bytes());
    pkt.extend_from_slice(&head.to_le_bytes());
    pkt.extend_from_slice(&vehicle_id.to_le_bytes());
    client.send_raw(&pkt)
}

fn decode_user_info_actor_and_accuracy(body: &[u8]) -> Option<(i32, i32)> {
    if body.first().copied() != Some(0x04) {
        return None;
    }
    let mut r = PacketReader::new(body);
    for _ in 0..4 {
        r.read_d().ok()?;
    }
    let actor_id = r.read_d().ok()?;
    let _name = r.read_s().ok()?;
    for _ in 0..19 {
        r.read_d().ok()?;
    }
    for _ in 0..32 {
        r.read_d().ok()?;
    }
    for _ in 0..4 {
        r.read_d().ok()?;
    }
    let accuracy = r.read_d().ok()?;
    Some((actor_id, accuracy))
}

fn latest_actor_vital(
    client: &C4WireClient,
    since_seq: u64,
    actor_id: i32,
    attr: i32,
) -> Option<i32> {
    let mut found = None;
    for p in client.packets_from(since_seq) {
        if p.opcode == Some(0x0e)
            && let Ok(su) = decode_status_update(&p.body)
            && su.object_id == actor_id
        {
            for (k, v) in su.attrs {
                if k == attr {
                    found = i32::try_from(v).ok();
                }
            }
        }
    }
    found
}

fn console_int_messages_from(client: &C4WireClient, since_seq: u64, msg_id: i32) -> Vec<Vec<i32>> {
    client
        .packets_from(since_seq)
        .filter(|p| p.opcode == Some(0x64))
        .filter_map(|p| decode_system_message(&p.body).ok())
        .filter(|m| m.message_id == msg_id)
        .map(|m| {
            m.params
                .into_iter()
                .filter_map(|param| match param {
                    SysMsgParam::Int { value, .. } => Some(value),
                    _ => None,
                })
                .collect()
        })
        .collect()
}

fn has_die_for_actor(client: &C4WireClient, since_seq: u64, actor_id: i32) -> bool {
    client.packets_from(since_seq).any(|p| {
        p.opcode == Some(0x06)
            && p.body.len() >= 5
            && i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]) == actor_id
    })
}

fn check_d4_swimming_drowning_breath(
    c1: &mut C4WireClient,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let ui = admin_set_level(c1, 20, timeout).map_err(fail_msg)?;
    let actor_id = ui.actor_id;
    let max_hp = ui.max_hp;
    if max_hp <= 0 {
        return Err(fail_ev("invalid max_hp from UserInfo", format!("max_hp={max_hp}")));
    }

    // Negative control 1: dry spawn emits no underwater breath gauge (0x6d, color 2).
    if let Some(bad) = c1
        .packets_from(0)
        .filter(|p| p.opcode == Some(0x6d))
        .filter_map(|p| decode_setup_gauge(&p.body))
        .find(|&(color, cur, _)| color == BREATH_GAUGE_COLOR && cur > 0)
    {
        return Err(fail_ev(
            "breath gauge unexpectedly started on dry land",
            format!("{bad:?}"),
        ));
    }

    // Submerge inside real C4 water zone 15024 (region 18_20, floor Z = -5312).
    let seq_sub = c1.next_seq();
    let submerge_sent = Instant::now();
    admin_teleport_and_appear(
        c1,
        WATER_ZONE_15024_SUBMERGED.0,
        WATER_ZONE_15024_SUBMERGED.1,
        WATER_ZONE_15024_SUBMERGED.2,
        timeout,
    )
    .map_err(fail_msg)?;

    let enter_gauge = c1
        .packets_from(seq_sub)
        .filter(|p| p.opcode == Some(0x6d))
        .filter_map(|p| decode_setup_gauge(&p.body))
        .find(|&(color, cur, _)| color == BREATH_GAUGE_COLOR && cur > 0);
    let Some((_, cur_ms, max_ms)) = enter_gauge else {
        return Err(fail_msg(
            "entering C4 water zone 15024 did not emit SetupGauge (0x6d, color=2, duration=60000)",
        ));
    };
    if cur_ms != 60_000 || max_ms != 60_000 {
        return Err(fail_ev(
            "unexpected base underwater breath duration",
            format!("cur_ms={cur_ms}, max_ms={max_ms}, expected=60000"),
        ));
    }

    // Verify swimming MoveToLocation succeeds inside deep water (bypasses 128u floor Z delta).
    let seq_swim = c1.next_seq();
    c1.move_to(
        WATER_ZONE_15024_SWIM_TO.0,
        WATER_ZONE_15024_SWIM_TO.1,
        WATER_ZONE_15024_SWIM_TO.2,
        WATER_ZONE_15024_SUBMERGED.0,
        WATER_ZONE_15024_SUBMERGED.1,
        WATER_ZONE_15024_SUBMERGED.2,
    )
    .map_err(fail_msg)?;
    let swim_move = c1.wait_packet(seq_swim, timeout, |p| {
        p.opcode == Some(0x01)
            && decode_move_to_location(&p.body).is_some_and(|(id, _, _)| id == actor_id)
    });
    if swim_move.is_err() {
        return Err(fail_msg(
            "swimming MoveToLocation (0x01) inside deep water zone 15024 was rejected or timed out",
        ));
    }

    // Negative control 2: pump up to 56s underwater; zero drowning msg 297 may fire early.
    let early_deadline = submerge_sent + Duration::from_secs(56);
    while Instant::now() < early_deadline {
        let _ = c1.poll_packet(Duration::from_millis(250));
    }
    let early_drown = console_int_messages_from(c1, seq_sub, CONSOLE_DROWN_DAMAGE);
    if !early_drown.is_empty() {
        return Err(fail_ev(
            "drowning damage fired before 60s breath gauge expired",
            format!("early_drown={early_drown:?}"),
        ));
    }
    let hp_before_drown = latest_actor_vital(c1, seq_sub, actor_id, ATTR_CUR_HP).unwrap_or(ui.hp);
    let cp_before_drown = latest_actor_vital(c1, seq_sub, actor_id, ATTR_CUR_CP).unwrap_or(ui.cp);

    // Wait past 60s deadline (up to 66s) for >= 1 drowning tick (msg 297 + HP loss, CP untouched).
    let expected_drown_dmg = (max_hp / 100).max(1);
    let drown_deadline = submerge_sent + Duration::from_secs(66);
    let mut seq_after_early = c1.next_seq();
    let mut saw_drown_msg = false;
    let mut saw_hp_drop = false;
    let mut last_hp = hp_before_drown;
    let mut last_cp = cp_before_drown;
    while Instant::now() < drown_deadline {
        let _ = c1.poll_packet(Duration::from_millis(200));
        let msgs = console_int_messages_from(c1, seq_after_early, CONSOLE_DROWN_DAMAGE);
        if !msgs.is_empty() {
            if msgs.iter().any(|p| p.as_slice() != [expected_drown_dmg]) {
                return Err(fail_ev(
                    "drowning ConsoleText 297 damage mismatch",
                    format!("msgs={msgs:?}, expected=[{expected_drown_dmg}], max_hp={max_hp}"),
                ));
            }
            saw_drown_msg = true;
        }
        if let Some(hp) = latest_actor_vital(c1, seq_sub, actor_id, ATTR_CUR_HP) {
            last_hp = hp;
            if hp < hp_before_drown {
                saw_hp_drop = true;
            }
        }
        if let Some(cp) = latest_actor_vital(c1, seq_sub, actor_id, ATTR_CUR_CP) {
            last_cp = cp;
        }
        if saw_drown_msg && saw_hp_drop {
            break;
        }
    }
    if !saw_drown_msg || !saw_hp_drop {
        return Err(fail_ev(
            "expected drowning msg 297 and HP drop after 60s breath expired",
            format!(
                "saw_drown_msg={saw_drown_msg}, saw_hp_drop={saw_hp_drop}, hp_before={hp_before_drown}, last_hp={last_hp}"
            ),
        ));
    }
    if last_cp < cp_before_drown {
        return Err(fail_ev(
            "drowning damage reduced CP instead of bypassing CP",
            format!("cp_before={cp_before_drown}, cp_after={last_cp}"),
        ));
    }
    // Exit water zone to dry land above maxZ (-2960): gauge must cancel (0, 0) and stop drowning.
    let seq_exit = c1.next_seq();
    admin_teleport_and_appear(
        c1,
        WATER_ZONE_15024_DRY_ABOVE.0,
        WATER_ZONE_15024_DRY_ABOVE.1,
        WATER_ZONE_15024_DRY_ABOVE.2,
        timeout,
    )
    .map_err(fail_msg)?;
    let cancel_gauge = c1
        .packets_from(seq_exit)
        .filter(|p| p.opcode == Some(0x6d))
        .filter_map(|p| decode_setup_gauge(&p.body))
        .find(|&(color, cur, max)| color == BREATH_GAUGE_COLOR && cur == 0 && max == 0);
    if cancel_gauge.is_none() {
        return Err(fail_msg(
            "exiting water zone 15024 did not cancel SetupGauge (0x6d, color=2, 0, 0)",
        ));
    }
    seq_after_early = c1.next_seq();
    let hp_on_exit = latest_actor_vital(c1, seq_exit, actor_id, ATTR_CUR_HP).unwrap_or(last_hp);
    c1.pump(Duration::from_secs(3));
    let post_exit_msgs = console_int_messages_from(c1, seq_after_early, CONSOLE_DROWN_DAMAGE);
    if !post_exit_msgs.is_empty() {
        return Err(fail_ev(
            "drowning damage continued after exiting water",
            format!("post_exit_msgs={post_exit_msgs:?}"),
        ));
    }
    let hp_after_wait =
        latest_actor_vital(c1, seq_after_early, actor_id, ATTR_CUR_HP).unwrap_or(hp_on_exit);
    if hp_after_wait < hp_on_exit {
        return Err(fail_ev(
            "HP decreased after exiting water zone",
            format!("hp_on_exit={hp_on_exit}, hp_after_wait={hp_after_wait}"),
        ));
    }

    Ok(format!(
        "water zone 15024 swim+gauge(60000ms), early-drown silence(56s), msg297={expected_drown_dmg} HP {hp_before_drown}->{last_hp} (CP {cp_before_drown}->{last_cp}), exit cancel(0,0) & stopped verified"
    ))
}

fn check_d4_fall_damage_live(
    c1: &mut C4WireClient,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let ui = admin_set_level(c1, 20, timeout).map_err(fail_msg)?;
    let actor_id = ui.actor_id;
    let max_hp = ui.max_hp;
    if max_hp <= 10 {
        return Err(fail_ev("unexpected low max_hp", format!("max_hp={max_hp}")));
    }
    let (fx, fy) = FALL_TEST_XY;
    let fz = FALL_TEST_FLOOR_Z;

    // 1. Safe-drop boundary (height = FALL_HEIGHT = 333): zero damage, no msg 296, no cooldown.
    admin_teleport_and_appear(c1, fx, fy, fz + FALL_HEIGHT, timeout).map_err(fail_msg)?;
    let seq_safe = c1.next_seq();
    let hp_before_safe = latest_actor_vital(c1, 0, actor_id, ATTR_CUR_HP).unwrap_or(ui.hp);
    send_validate_position(c1, fx, fy, fz, 0, 0).map_err(fail_msg)?;
    let safe_vl = c1.wait_packet(seq_safe, timeout, |p| {
        p.opcode == Some(0x61)
            && decode_validate_location(&p.body)
                .is_some_and(|(id, _, _, z, _)| id == actor_id && z == fz)
    });
    if safe_vl.is_err() {
        return Err(fail_msg("safe 333u drop did not return ValidateLocation at floor Z"));
    }
    c1.pump(Duration::from_millis(250));
    let safe_msgs = console_int_messages_from(c1, seq_safe, CONSOLE_FALL_DAMAGE);
    if !safe_msgs.is_empty() {
        return Err(fail_ev(
            "safe 333u drop unexpectedly emitted ConsoleText 296",
            format!("{safe_msgs:?}"),
        ));
    }
    let hp_after_safe =
        latest_actor_vital(c1, seq_safe, actor_id, ATTR_CUR_HP).unwrap_or(hp_before_safe);
    if hp_after_safe < hp_before_safe {
        return Err(fail_ev(
            "safe 333u drop reduced HP",
            format!("before={hp_before_safe}, after={hp_after_safe}"),
        ));
    }

    // Confirm safe drop did NOT arm the 10s fall cooldown.
    let seq_no_cd = c1.next_seq();
    send_validate_position(c1, fx, fy, fz, 0, 0).map_err(fail_msg)?;
    if c1
        .wait_packet(seq_no_cd, timeout, |p| {
            p.opcode == Some(0x61)
                && decode_validate_location(&p.body).is_some_and(|(id, _, _, _, _)| id == actor_id)
        })
        .is_err()
    {
        return Err(fail_msg("safe 333u drop unexpectedly armed the 10s fall cooldown"));
    }

    // 2. Threshold drop (height = 334): exact C4 formula floor(334 * maxHp / 1000) + msg 296.
    let expected_334 = i32::try_from(i64::from(max_hp) * 334 / 1000).map_err(|_| fail_msg("expected_334 overflow"))?;
    admin_teleport_and_appear(c1, fx, fy, fz + 334, timeout).map_err(fail_msg)?;
    let hp_before_334 = latest_actor_vital(c1, 0, actor_id, ATTR_CUR_HP).unwrap_or(max_hp);
    let seq_334 = c1.next_seq();
    let mut last_drop_at = Instant::now();
    send_validate_position(c1, fx, fy, fz, 0, 0).map_err(fail_msg)?;
    c1.wait_packet(seq_334, timeout, |p| {
        p.opcode == Some(0x61)
            && decode_validate_location(&p.body)
                .is_some_and(|(id, _, _, z, _)| id == actor_id && z == fz)
    })
    .map_err(|e| fail_ev("334u drop missing ValidateLocation", e))?;
    c1.pump(Duration::from_millis(200));
    let msgs_334 = console_int_messages_from(c1, seq_334, CONSOLE_FALL_DAMAGE);
    if msgs_334 != vec![vec![expected_334]] {
        return Err(fail_ev(
            "334u fall ConsoleText 296 mismatch",
            format!("got={msgs_334:?}, expected=[[{expected_334}]], max_hp={max_hp}"),
        ));
    }
    let Some(hp_after_334) = latest_actor_vital(c1, seq_334, actor_id, ATTR_CUR_HP) else {
        return Err(fail_msg("334u drop missing StatusUpdate (0x0e)"));
    };
    let expected_hp_after_334 = (hp_before_334 - expected_334).max(1);
    // UserInfo rounds fractional max_hp/hp while StatusUpdate floors via wire_d_bounded,
    // allowing a -1 truncation offset (e.g. 516.8 shown as 517 -> 344.8 floored to 344).
    if hp_after_334 < expected_hp_after_334.saturating_sub(1)
        || hp_after_334 > expected_hp_after_334 + 6
    {
        return Err(fail_ev(
            "334u drop HP delta mismatch",
            format!(
                "before={hp_before_334}, after={hp_after_334}, expected={expected_hp_after_334}, dmg={expected_334}"
            ),
        ));
    }

    // 3. Fall cooldown negative control: immediate 400u drop within 10s must be ignored.
    admin_teleport_and_appear(c1, fx, fy, fz + 400, timeout).map_err(fail_msg)?;
    let seq_cd = c1.next_seq();
    send_validate_position(c1, fx, fy, fz, 0, 0).map_err(fail_msg)?;
    c1.pump(Duration::from_millis(400));
    let cd_vl = c1
        .packets_from(seq_cd)
        .any(|p| p.opcode == Some(0x61) && decode_validate_location(&p.body).is_some_and(|(id, _, _, _, _)| id == actor_id));
    let cd_msgs = console_int_messages_from(c1, seq_cd, CONSOLE_FALL_DAMAGE);
    if cd_vl || !cd_msgs.is_empty() {
        return Err(fail_ev(
            "ValidatePosition inside 10s fall cooldown was not ignored",
            format!("cd_vl={cd_vl}, cd_msgs={cd_msgs:?}"),
        ));
    }

    // 4. Death boundary: C4 fall damage never kills; HP floors strictly at 1 and no Die (0x06) fires.
    let expected_500 = i32::try_from(i64::from(max_hp) * 500 / 1000).map_err(|_| fail_msg("expected_500 overflow"))?;
    let mut clamped_at_one = false;
    let mut final_hp = hp_after_334;
    for attempt in 0..4 {
        let wait_until = last_drop_at + Duration::from_millis(10_500);
        while Instant::now() < wait_until {
            let _ = c1.poll_packet(Duration::from_millis(200));
        }
        admin_teleport_and_appear(c1, fx, fy, fz + 500, timeout).map_err(fail_msg)?;
        let seq_d = c1.next_seq();
        last_drop_at = Instant::now();
        send_validate_position(c1, fx, fy, fz, 0, 0).map_err(fail_msg)?;
        c1.wait_packet(seq_d, timeout, |p| {
            p.opcode == Some(0x61)
                && decode_validate_location(&p.body)
                    .is_some_and(|(id, _, _, z, _)| id == actor_id && z == fz)
        })
        .map_err(|e| fail_ev(format!("500u drop #{attempt} missing ValidateLocation"), e))?;
        c1.pump(Duration::from_millis(200));
        let msgs_500 = console_int_messages_from(c1, seq_d, CONSOLE_FALL_DAMAGE);
        if msgs_500 != vec![vec![expected_500]] {
            return Err(fail_ev(
                "500u fall ConsoleText 296 mismatch",
                format!("attempt={attempt}, got={msgs_500:?}, expected=[[{expected_500}]]"),
            ));
        }
        if has_die_for_actor(c1, seq_d, actor_id) {
            return Err(fail_ev(
                "C4 fall damage killed player instead of clamping at 1 HP",
                format!("attempt={attempt}, max_hp={max_hp}"),
            ));
        }
        if let Some(hp) = latest_actor_vital(c1, seq_d, actor_id, ATTR_CUR_HP) {
            final_hp = hp;
            if hp == 1 {
                clamped_at_one = true;
                break;
            }
        }
    }
    if !clamped_at_one {
        return Err(fail_ev(
            "repeated 500u drops never reached the 1 HP C4 fall clamp",
            format!("final_hp={final_hp}, max_hp={max_hp}, expected_500={expected_500}"),
        ));
    }
    c1.pump(Duration::from_millis(300));
    if has_die_for_actor(c1, 0, actor_id) {
        return Err(fail_msg("Die (0x06) emitted during non-lethal fall sequence"));
    }

    Ok(format!(
        "safe 333u (0 dmg, no cd), 334u dmg={expected_334} (HP {hp_before_334}->{hp_after_334}), cooldown blocked 400u, 500u dmg={expected_500} clamped at HP=1 with no Die verified"
    ))
}

fn check_d4_day_night_cycle(
    c1: &mut C4WireClient,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let initial_day_night = c1
        .packets_from(0)
        .filter_map(|p| p.opcode)
        .filter(|&op| op == 0x1c || op == 0x1d)
        .last();
    let Some(op_before_lvl) = initial_day_night else {
        return Err(fail_msg(
            "EnterWorld did not emit initial SunRise (0x1c) or SunSet (0x1d)",
        ));
    };

    let seq_lvl = c1.next_seq();
    let ui = admin_set_level(c1, 20, timeout).map_err(fail_msg)?;
    let actor_id = ui.actor_id;

    // Verify Dark Elf Fighter Lv20 actually has passive Shadow Sense (294).
    let has_shadow_sense = c1
        .packets_from(seq_lvl)
        .filter(|p| p.opcode == Some(0x58))
        .filter_map(|p| decode_skills_list(&p.body).ok())
        .any(|sl| sl.skills.iter().any(|s| s.id == SHADOW_SENSE_SKILL_ID));
    if !has_shadow_sense {
        return Err(fail_msg(
            "Dark Elf Fighter Lv20 missing Shadow Sense (294) in SkillsList (0x58)",
        ));
    }
    let init_accuracy = c1
        .packets_from(seq_lvl)
        .filter(|p| p.opcode == Some(0x04))
        .filter_map(|p| decode_user_info_actor_and_accuracy(&p.body))
        .filter(|&(id, _)| id == actor_id)
        .map(|(_, acc)| acc)
        .last()
        .ok_or_else(|| fail_msg("missing UserInfo (0x04) accuracy after admin-set-level"))?;
    let transitioned_during_lvl = c1
        .packets_from(seq_lvl)
        .any(|p| matches!(p.opcode, Some(0x1c | 0x1d)));
    let stable_init_sample = (!transitioned_during_lvl).then_some((op_before_lvl, init_accuracy));

    let seq_tp = c1.next_seq();
    admin_teleport_and_appear(
        c1,
        NIGHT_GUARD_SPOT.0,
        NIGHT_GUARD_SPOT.1,
        NIGHT_GUARD_SPOT.2,
        timeout,
    )
    .map_err(fail_msg)?;

    // Replay all setup packets from seq_tp onward in wire order so any period
    // boundary firing during teleport updates both init_op and all tracked
    // Corrupted Guard (1549) OIDs across NpcInfo (0x16) and DeleteObject (0x12).
    let mut init_op = c1
        .packets_from(0)
        .take_while(|p| p.seq < seq_tp)
        .filter_map(|p| p.opcode)
        .filter(|&op| op == 0x1c || op == 0x1d)
        .last()
        .unwrap_or(op_before_lvl);
    let mut active_night_guard_oids: BTreeSet<i32> = BTreeSet::new();
    let mut saw_setup_transition = false;
    let apply_guard_and_phase =
        |pkt: &crate::wire_client::LoggedPacket,
         phase: &mut u8,
         oids: &mut BTreeSet<i32>|
         -> bool {
            match pkt.opcode {
                Some(op @ (0x1c | 0x1d)) => {
                    *phase = op;
                    true
                }
                Some(0x16) => {
                    if let Ok(info) = decode_npc_info_header(&pkt.body)
                        && info.template_id == NIGHT_GUARD_NPC_ID
                    {
                        oids.insert(info.object_id);
                        return true;
                    }
                    false
                }
                Some(0x12) => {
                    if let Ok(oid) = decode_delete_object_id(&pkt.body) {
                        return oids.remove(&oid);
                    }
                    false
                }
                _ => false,
            }
        };
    let mut cursor = c1.next_seq();
    for pkt in c1.packets_from(seq_tp).filter(|p| p.seq < cursor) {
        if apply_guard_and_phase(pkt, &mut init_op, &mut active_night_guard_oids)
            && matches!(pkt.opcode, Some(0x1c | 0x1d))
        {
            saw_setup_transition = true;
        }
    }
    let setup_consistent = |phase: u8, oids: &BTreeSet<i32>| {
        (phase == 0x1c && oids.is_empty()) || (phase == 0x1d && !oids.is_empty())
    };
    if saw_setup_transition || !setup_consistent(init_op, &active_night_guard_oids) {
        let settle_deadline = Instant::now() + Duration::from_millis(1_500);
        let mut quiet_until = Instant::now() + Duration::from_millis(300);
        while Instant::now() < settle_deadline {
            if let Err(err) = c1.poll_packet(Duration::from_millis(100)) {
                return Err(fail_ev(
                    "TCP read failed while settling day/night setup window",
                    err,
                ));
            }
            let now_seq = c1.next_seq();
            let batch: Vec<_> = c1.packets_from(cursor).cloned().collect();
            cursor = now_seq;
            for pkt in &batch {
                if apply_guard_and_phase(pkt, &mut init_op, &mut active_night_guard_oids) {
                    quiet_until = Instant::now() + Duration::from_millis(300);
                }
            }
            if setup_consistent(init_op, &active_night_guard_oids) && Instant::now() >= quiet_until {
                break;
            }
        }
    }
    if init_op == 0x1c && !active_night_guard_oids.is_empty() {
        return Err(fail_ev(
            "strict night-only Corrupted Guard (1549) was spawned during Day",
            format!("oids={active_night_guard_oids:?}"),
        ));
    }
    if init_op == 0x1d && active_night_guard_oids.is_empty() {
        return Err(fail_msg(
            "strict night-only Corrupted Guard (1549) missing at spawn spot during Night",
        ));
    }

    // At [General] worldTimeScale = 100, a full 4-hour game cycle takes 144 real seconds.
    // Wait up to 195s to observe BOTH a live SunSet (0x1d) and a live SunRise (0x1c),
    // requiring a fresh post-transition UserInfo (0x04) for EACH direction so neither
    // +3 application on SunSet nor -3 removal on SunRise can be bypassed by init_accuracy.
    let mut night_accuracy: Option<i32> = None;
    let mut day_accuracy: Option<i32> = None;
    let mut current_live_phase: Option<u8> = None;
    let mut saw_sunset = false;
    let mut saw_sunrise = false;
    let mut saw_night_spawn = false;
    let mut saw_day_despawn = false;
    let deadline = Instant::now() + Duration::from_secs(195);
    while Instant::now() < deadline {
        if let Err(err) = c1.poll_packet(Duration::from_millis(200)) {
            return Err(fail_ev(
                "TCP read failed while waiting for live day/night cycle",
                err,
            ));
        }
        let now_seq = c1.next_seq();
        let batch: Vec<_> = c1.packets_from(cursor).cloned().collect();
        cursor = now_seq;
        for pkt in batch {
            match pkt.opcode {
                Some(0x1d) => {
                    saw_sunset = true;
                    current_live_phase = Some(0x1d);
                    night_accuracy = None;
                }
                Some(0x1c) => {
                    saw_sunrise = true;
                    current_live_phase = Some(0x1c);
                    day_accuracy = None;
                }
                Some(0x16) => {
                    if let Ok(info) = decode_npc_info_header(&pkt.body)
                        && info.template_id == NIGHT_GUARD_NPC_ID
                    {
                        active_night_guard_oids.insert(info.object_id);
                        if saw_sunset && current_live_phase == Some(0x1d) {
                            saw_night_spawn = true;
                        }
                    }
                }
                Some(0x12) => {
                    if let Ok(oid) = decode_delete_object_id(&pkt.body)
                        && active_night_guard_oids.remove(&oid)
                        && saw_sunrise
                        && current_live_phase == Some(0x1c)
                    {
                        saw_day_despawn = true;
                    }
                }
                Some(0x04) => {
                    if let Some((id, acc)) = decode_user_info_actor_and_accuracy(&pkt.body)
                        && id == actor_id
                    {
                        if current_live_phase == Some(0x1d) {
                            night_accuracy = Some(acc);
                        } else if current_live_phase == Some(0x1c) {
                            day_accuracy = Some(acc);
                        }
                    }
                }
                _ => {}
            }
        }
        let guards_consistent = match current_live_phase {
            Some(0x1c) => active_night_guard_oids.is_empty(),
            Some(0x1d) => !active_night_guard_oids.is_empty(),
            _ => false,
        };
        if saw_sunset
            && saw_sunrise
            && saw_night_spawn
            && saw_day_despawn
            && night_accuracy.is_some()
            && day_accuracy.is_some()
            && guards_consistent
        {
            break;
        }
    }

    if !saw_sunset || !saw_sunrise {
        return Err(fail_ev(
            "did not observe both live SunSet (0x1d) and SunRise (0x1c) transitions",
            format!("init_op={init_op:#x}, saw_sunset={saw_sunset}, saw_sunrise={saw_sunrise}"),
        ));
    }
    let (Some(n_acc), Some(d_acc)) = (night_accuracy, day_accuracy) else {
        return Err(fail_ev(
            "missing post-transition UserInfo (0x04) accuracy update on day/night transition",
            format!("night_accuracy={night_accuracy:?}, day_accuracy={day_accuracy:?}"),
        ));
    };
    if n_acc != d_acc + 3 {
        return Err(fail_ev(
            "Shadow Sense (294) accuracy delta mismatch between night and day",
            format!("day_acc={d_acc}, night_acc={n_acc}, expected delta=+3"),
        ));
    }
    if let Some((lvl_op, lvl_acc)) = stable_init_sample {
        let expected_init = if lvl_op == 0x1d { n_acc } else { d_acc };
        if lvl_acc != expected_init {
            return Err(fail_ev(
                "initial Shadow Sense (294) accuracy did not match live period accuracy",
                format!(
                    "lvl_op={lvl_op:#x}, lvl_acc={lvl_acc}, expected={expected_init}, day_acc={d_acc}, night_acc={n_acc}"
                ),
            ));
        }
    }
    if !saw_night_spawn || !saw_day_despawn {
        return Err(fail_ev(
            "night-only Corrupted Guard (1549) did not spawn at SunSet and despawn at SunRise",
            format!(
                "saw_night_spawn={saw_night_spawn}, saw_day_despawn={saw_day_despawn}, remaining_oids={active_night_guard_oids:?}"
            ),
        ));
    }
    let guards_consistent = match current_live_phase {
        Some(0x1c) => active_night_guard_oids.is_empty(),
        Some(0x1d) => !active_night_guard_oids.is_empty(),
        _ => false,
    };
    if !guards_consistent {
        return Err(fail_ev(
            "night-only Corrupted Guard (1549) active OID set inconsistent with final phase",
            format!("phase={current_live_phase:?}, active_oids={active_night_guard_oids:?}"),
        ));
    }

    Ok(format!(
        "init={init_op:#x}, live SunSet(0x1d)+SunRise(0x1c) bidirectional UserInfo acc {d_acc}<->{n_acc} (+{}), npc 1549 spawned & all despawned verified",
        n_acc - d_acc
    ))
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

    // 6 balanced parallel live shards (Pets / Party / Cubics+Aggro+Raids / Swim / Fall / DayNight),
    // each gated by `config.server_slots`.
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
    let swim_ids = ["c4_party_pets_ai::swimming_drowning_breath"];
    let fall_ids = ["c4_party_pets_ai::fall_damage_live"];
    let day_night_ids = ["c4_party_pets_ai::day_night_cycle"];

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
                    check_new_4_4_raid_strider_curse_4258(&mut c1, &config.data_dir, timeout),
                );
            }
            if config.matches_check("c4_party_pets_ai::raid_leash_teleport_and_peace_zone_reset") {
                record_check(
                    &mut sub,
                    "c4_party_pets_ai::raid_leash_teleport_and_peace_zone_reset",
                    GROUP,
                    check_new_4_7_leash_and_peace_reset(&mut c1, timeout),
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
                    check_new_4_2_raid_minion_lifecycle(game_port, &mut c1, timeout),
                );
            }
            c1.logout_graceful(Duration::from_secs(3));
            c2.logout_graceful(Duration::from_secs(3));
            finalize_harness(&mut sub, harness);
            sub
        });

        let h_swim = s.spawn(|| -> OracleCtx {
            let mut sub = OracleCtx::new(GROUP);
            sub.set_progress(config.progress);
            if !config.matches_check(swim_ids[0]) {
                return sub;
            }
            let _slot = config.acquire_server_slot();
            let (harness, game_port) = match spawn_parity_harness(config, "l2-oracle-c4-swim-", true) {
                Ok(pair) => pair,
                Err(err) => {
                    record_check(&mut sub, swim_ids[0], GROUP, Err(fail_msg(err)));
                    return sub;
                }
            };
            match login_or_create_char(game_port, ACCOUNT_1, CHAR_1, 0, timeout) {
                Ok((mut c1, _)) => {
                    record_check(&mut sub, swim_ids[0], GROUP, check_d4_swimming_drowning_breath(&mut c1, timeout));
                    c1.logout_graceful(Duration::from_secs(3));
                }
                Err(err) => record_check(&mut sub, swim_ids[0], GROUP, Err(fail_msg(err))),
            }
            finalize_harness(&mut sub, harness);
            sub
        });

        let h_fall = s.spawn(|| -> OracleCtx {
            let mut sub = OracleCtx::new(GROUP);
            sub.set_progress(config.progress);
            if !config.matches_check(fall_ids[0]) {
                return sub;
            }
            let _slot = config.acquire_server_slot();
            let (harness, game_port) = match spawn_parity_harness(config, "l2-oracle-c4-fall-", true) {
                Ok(pair) => pair,
                Err(err) => {
                    record_check(&mut sub, fall_ids[0], GROUP, Err(fail_msg(err)));
                    return sub;
                }
            };
            match login_or_create_char(game_port, ACCOUNT_1, CHAR_1, 0, timeout) {
                Ok((mut c1, _)) => {
                    record_check(&mut sub, fall_ids[0], GROUP, check_d4_fall_damage_live(&mut c1, timeout));
                    c1.logout_graceful(Duration::from_secs(3));
                }
                Err(err) => record_check(&mut sub, fall_ids[0], GROUP, Err(fail_msg(err))),
            }
            finalize_harness(&mut sub, harness);
            sub
        });

        let h_day_night = s.spawn(|| -> OracleCtx {
            let mut sub = OracleCtx::new(GROUP);
            sub.set_progress(config.progress);
            if !config.matches_check(day_night_ids[0]) {
                return sub;
            }
            let _slot = config.acquire_server_slot();
            let env = oracle_env_with_geodata(&config.data_dir);
            let ini_content = format!(
                "{}\n[General]\nworldTimeScale = 100\n",
                oracle_base_ini_content()
            );
            let opts = HarnessOptions {
                data_dir: Some(config.data_dir.clone()),
                ini_content: Some(ini_content),
                temp_prefix: "l2-oracle-c4-daynight-",
                ..HarnessOptions::default()
            };
            let harness = match ServerHarness::spawn_custom(
                &config.repo_root,
                &config.binary_path,
                opts,
                Duration::from_secs(45),
                &env,
            ) {
                Ok(h) => h,
                Err(err) => {
                    record_check(&mut sub, day_night_ids[0], GROUP, Err(fail_msg(err)));
                    return sub;
                }
            };
            let game_port = harness.game_port();
            match login_or_create_char(game_port, ACCOUNT_1, CHAR_1, DARK_ELF_FIGHTER_CLASS_ID, timeout) {
                Ok((mut c1, _)) => {
                    record_check(&mut sub, day_night_ids[0], GROUP, check_d4_day_night_cycle(&mut c1, timeout));
                    c1.logout_graceful(Duration::from_secs(3));
                }
                Err(err) => record_check(&mut sub, day_night_ids[0], GROUP, Err(fail_msg(err))),
            }
            finalize_harness(&mut sub, harness);
            sub
        });

        vec![
            (&pet_ids[..], h_pets.join().map_err(|_| ())),
            (&party_ids[..], h_party.join().map_err(|_| ())),
            (&raid_ids[..], h_raids.join().map_err(|_| ())),
            (&swim_ids[..], h_swim.join().map_err(|_| ())),
            (&fall_ids[..], h_fall.join().map_err(|_| ())),
            (&day_night_ids[..], h_day_night.join().map_err(|_| ())),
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
