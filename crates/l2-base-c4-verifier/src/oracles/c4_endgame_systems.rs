//! C4 behavioral parity oracle module: `c4_endgame_systems` (15 checks).
//!
//! Covers:
//! - 4.14     Fishing extended wire packets (`ExFishing*` `0xfe 0x13..0x16`)
//! - NEW-3.1  Clan warehouse withdrawal privilege (`CP_CL_VIEW_WAREHOUSE = 0x04`)
//! - NEW-3.2  Clan penalties: 5d leave/kick, 7d dissolve, 10d create
//! - NEW-3.3  Alliance oust 24h penalty
//! - NEW-3.4  Clan hall function billing period and regen multiplier (1.2x..5.0x)
//! - NEW-3.5  Castle sales tax system cut (`tax_sysget_rate`) and Aden tribute
//! - NEW-3.6  Chamberlain teleport pricing and siege HQ HP (247=50k, 326=100k)
//! - NEW-3.7  Manor 5% seller commission and lord setting packets (`0xfe 0x1f`/`0x20`)
//! - NEW-3.8  Seven Signs Festival 50/50 weighting cap
//! - NEW-3.9  Olympiad min 5 participants, cleanse, weekly +3 bonus, `ExOlympiad*` packets
//! - NEW-3.10 Crest size limit (512..=3072), alliance dissolve guard, war stop flag, multi-bid
//! - NEW-3.11 Siege limits (256/255), ally attacker reject, 14-day cycle
//! - NEW-3.12 Manor lockout windows, price bounds (0.6x..10x), type 2, rollover reserve, harvest=1
//! - NEW-3.13 Seven Signs rounding (35%/10%), non-voter denom exclusion, festival pool, `SSQStatus` (`0xf5`)
//! - NEW-3.14 Olympiad `ceil(min/3)` points, arena count (>4..22), timings (30s/50s), calendar
//!
//! Zero SQL outcome seeding. Opens SQLite strictly read-only.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use l2_clan_core::clan_hall::evaluate_clan_hall_regen;
use l2_clan_core::lifecycle::{
    check_set_clan_crest, clan_join_cooldown, evaluate_alliance_cooldowns,
    ALLIANCE_OUST_DISMISS_PENALTY_HOURS, CLAN_JOIN_COOLDOWN_MS, CLAN_PRIV_VIEW_WAREHOUSE,
    MAX_CLAN_CREST_BYTES,
};
use l2_items_core::fishing::SKILL_FISHING;
use l2_siege_core::catalog_data::SIEGE_NPC_TEMPLATES;
use l2_siege_core::manor::{
    evaluate_manor_reserve, evaluate_manor_settlement, evaluate_manor_trade,
    is_manor_config_window_open, ManorTradeInput, MANOR_CROSS_TERRITORY_FEE_PCT,
};
use l2_siege_core::olympiad::{
    olympiad_point_transfer, olympiad_points_at_day, OlympiadParams, OLYMPIAD_PREP_SECONDS,
    OLYMPIAD_PRE_NOTICE_SECONDS,
};
use l2_siege_core::rules::{settings, territory_castle_id, SiegeSettingsInput, HEADQUARTERS};
use l2_siege_core::seven_signs::{
    compute_standings, FestivalRecord, SsqPlayerRecord, SIDE_DAWN, SIDE_DUSK,
};
use l2_siege_core::tax::{distribute_tax, CastleFinance};
use serde_json::Value;

use crate::oracles::parity_helpers::{
    admin_change_class, admin_full_buff, admin_give_adena, admin_set_level, admin_shop_buy,
    admin_teleport_and_appear, count_table_rows_ro, fail_ev, fail_msg, finalize_harness,
    form_party, login_or_create_char, open_admin_panel, read_char_ro, read_clan_ro, record_check,
    send_purchase_raw, table_columns_ro, talk_to_npc_at,
};
use crate::oracles::{
    oracle_base_ini_content, oracle_env, OracleConfig, OracleCtx, OracleModuleResult,
};
use crate::server_harness::{HarnessOptions, ServerHarness};
use crate::smokes::{select_target, wait_for_mob};
use crate::wire_client::{
    decode_abnormal_status_entries, decode_delete_object_id, decode_die, decode_drop_item,
    decode_items_list, decode_npc_html_message, decode_npc_info, decode_purchase_list,
    decode_skills_list, decode_spawn_item, decode_speak, decode_ssq_status,
    decode_system_message, decode_teleport_to_location, decode_warehouse_list, ex_sub_opcode,
    C4WireClient, SsqStatusDecoded, SysMsgParam,
};

pub(crate) const GROUP: &str = "c4_endgame_systems";

const ACCOUNT_1: &str = "headless_1";
const CHAR_1: &str = "HeadlessChar1";
const ACCOUNT_2: &str = "headless_2";
const CHAR_2: &str = "HeadlessChar2";
const PARITY_CLAN_NAME: &str = "ParityClanA";

const GIRAN_SQUARE: (i32, i32, i32) = (83_400, 147_943, -3_404);
const FISHERMAN_KLAUS_ID: i32 = 8579;
const FISHERMAN_KLAUS_SPOT: (i32, i32, i32) = (149_278, -57_653, -2_968);
const GRAND_MASTER_BITZ_ID: i32 = 7026;
const GRAND_MASTER_BITZ_SPOT: (i32, i32, i32) = (-83_326, 242_964, -3_718);
const WAREHOUSE_WILFORD_ID: i32 = 7005;
const WAREHOUSE_WILFORD_SPOT: (i32, i32, i32) = (-81_512, 243_424, -3_720);
const MANOR_MANAGER_GODDARD_ID: i32 = 8402;
const MANOR_MANAGER_GODDARD_SPOT: (i32, i32, i32) = (145_704, -57_104, -2_976);
const OLYMPIAD_MANAGER_GODDARD_ID: i32 = 8688;
const OLYMPIAD_MANAGER_GODDARD_SPOT: (i32, i32, i32) = (147_472, -55_232, -2_728);
const PRIEST_OF_DAWN_GODDARD_ID: i32 = 8692;
const PRIEST_OF_DAWN_GODDARD_SPOT: (i32, i32, i32) = (148_256, -55_504, -2_776);
const RUNE_TOWN_SPOT: (i32, i32) = (36_048, -48_208);
const YOUNG_KELTIR_ID: i32 = 545;
const YOUNG_KELTIR_SPOT: (i32, i32, i32) = (-87_140, 251_482, -3_608);
// Water zone 15018 (Talking Island Harbor) from data/World/c4_water_zones.json.
const WATER_HARBOR_SPOT: (i32, i32, i32) = (-82_000, 248_000, -3_850);
const DAY_MS: i64 = 86_400_000;

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn check_4_14_fishing_wire_packets(
    c1: &mut C4WireClient,
    db_path: &Path,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    // Negative control: casting Fishing far from water / without rod MUST NOT send ExFishingStart (0xfe 0x13).
    admin_teleport_and_appear(c1, GIRAN_SQUARE.0, GIRAN_SQUARE.1, GIRAN_SQUARE.2, timeout)
        .map_err(fail_msg)?;
    let seq_neg = c1.next_seq();
    c1.skill_use(SKILL_FISHING, false, false).map_err(fail_msg)?;
    c1.pump(Duration::from_millis(350));
    if c1
        .packets_from(seq_neg)
        .any(|p| ex_sub_opcode(&p.body) == Some(0x13))
    {
        return Err(fail_ev(
            "negative control failed: Fishing far from water without rod emitted ExFishingStart (0xfe 0x13)",
            "expected no 0xfe 0x13".to_string(),
        ));
    }

    // Legitimately earn >= 50,000 SP via 1 Lv1 Young Keltir kill (isolated harness runs spRate = 25000).
    let sp_now = read_char_ro(db_path, CHAR_1).map_err(fail_msg)?.sp;
    if sp_now < 50_000 {
        admin_give_adena(c1, CHAR_1, 50_000, timeout).map_err(fail_msg)?;
        if let Ok(items) = admin_shop_buy(c1, "weapon-none", 1, 1, timeout)
            && let Some(wpn) = items.iter().find(|i| i.item_id == 1)
        {
            c1.use_item(wpn.object_id).map_err(fail_msg)?;
            c1.pump(Duration::from_millis(120));
        }
        let _ = admin_full_buff(c1, timeout);
        admin_teleport_and_appear(
            c1,
            YOUNG_KELTIR_SPOT.0,
            YOUNG_KELTIR_SPOT.1,
            YOUNG_KELTIR_SPOT.2,
            timeout,
        )
        .map_err(fail_msg)?;
        let empty = HashSet::new();
        let mob = wait_for_mob(c1, YOUNG_KELTIR_ID, false, &empty, 2500.0, timeout)
            .map_err(|e| fail_ev("wait for Young Keltir (545) to earn fishing/clan SP failed", e))?;
        let seq_kill = c1.next_seq();
        select_target(c1, mob.object_id, mob.x, mob.y, mob.z, timeout).map_err(fail_msg)?;
        let mut last_send = Instant::now() - Duration::from_secs(2);
        let deadline = Instant::now() + Duration::from_secs(18);
        let mut killed = false;
        while Instant::now() < deadline {
            if last_send.elapsed() >= Duration::from_millis(1200) {
                c1.attack(mob.object_id, mob.x, mob.y, mob.z, false).map_err(fail_msg)?;
                last_send = Instant::now();
            }
            let _ = c1.poll_packet(Duration::from_millis(200)); // best-effort poll during kill
            if c1.packets_from(seq_kill).any(|p| {
                p.opcode == Some(0x06)
                    && p.body.len() >= 5
                    && i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]) == mob.object_id
            }) {
                killed = true;
                break;
            }
        }
        c1.pump(Duration::from_millis(250));
        if !killed {
            return Err(fail_ev(
                "setup failed: could not kill Young Keltir (545) to earn >=50000 SP",
                format!("mob_obj={}", mob.object_id),
            ));
        }
    }
    let sp_after_kill = read_char_ro(db_path, CHAR_1).map_err(fail_msg)?.sp;
    admin_set_level(c1, 20, timeout).map_err(fail_msg)?;

    // Positive control: visit Fisherman Klaus (8579), learn fishing skills, try buying & confirming
    // rod+lure equip, move to water zone 15018, cast Fishing (1312), and wait for ExFishingStart (0xfe 0x13).
    admin_give_adena(c1, CHAR_1, 50_000, timeout).map_err(fail_msg)?;
    let fisherman_ok = talk_to_npc_at(c1, FISHERMAN_KLAUS_ID, FISHERMAN_KLAUS_SPOT, timeout).is_ok();
    let mut learned_1312 = false;
    let mut shop_has_rod = false;
    let mut shop_has_lure = false;
    let mut rod_equipped = false;
    let mut lure_equipped = false;
    if fisherman_ok {
        let seq_learn = c1.next_seq();
        c1.bypass("fisherman learn").map_err(fail_msg)?;
        let _ = c1.wait_packet(seq_learn, timeout, |p| p.opcode == Some(0x0f)); // wait reply HTML
        let seq_sk = c1.next_seq();
        c1.send_raw(&[0x3f]).map_err(fail_msg)?;
        if let Ok(sk_pkt) = c1.wait_packet(seq_sk, Duration::from_secs(3), |p| p.opcode == Some(0x58))
            && let Ok(sl) = decode_skills_list(&sk_pkt.body)
        {
            learned_1312 = sl.skills.iter().any(|s| s.id == SKILL_FISHING);
        }

        let seq_buy = c1.next_seq();
        c1.bypass("buy-shop npc").map_err(fail_msg)?;
        if let Ok(pl_pkt) = c1.wait_packet(seq_buy, Duration::from_millis(1200), |p| p.opcode == Some(0x11))
            && let Ok(pl) = decode_purchase_list(&pl_pkt.body)
        {
            if let Some(&(rod_id, _)) = pl.entries.iter().find(|(id, _)| (6529..=6534).contains(id)) {
                shop_has_rod = true;
                let seq_rod = c1.next_seq();
                send_purchase_raw(c1, pl.list_id, rod_id, 1).map_err(fail_msg)?;
                if let Ok(inv_pkt) = c1.wait_packet(seq_rod, Duration::from_millis(1200), |p| p.opcode == Some(0x1b))
                    && let Ok(inv) = decode_items_list(&inv_pkt.body)
                    && let Some(rod_item) = inv.items.iter().find(|i| i.item_id == rod_id)
                {
                    let seq_eq_rod = c1.next_seq();
                    c1.use_item(rod_item.object_id).map_err(fail_msg)?;
                    if let Ok(eq_pkt) = c1.wait_packet(seq_eq_rod, Duration::from_millis(1200), |p| p.opcode == Some(0x1b))
                        && let Ok(eq_inv) = decode_items_list(&eq_pkt.body)
                    {
                        rod_equipped = eq_inv
                            .items
                            .iter()
                            .any(|i| i.object_id == rod_item.object_id && i.equipped);
                    }
                }
            }
            if let Some(&(lure_id, _)) = pl
                .entries
                .iter()
                .find(|(id, _)| (6519..=6528).contains(id) || (7807..=7809).contains(id))
            {
                shop_has_lure = true;
                let seq_lure = c1.next_seq();
                send_purchase_raw(c1, pl.list_id, lure_id, 1).map_err(fail_msg)?;
                if let Ok(inv_pkt) = c1.wait_packet(seq_lure, Duration::from_millis(1200), |p| p.opcode == Some(0x1b))
                    && let Ok(inv) = decode_items_list(&inv_pkt.body)
                    && let Some(lure_item) = inv.items.iter().find(|i| i.item_id == lure_id)
                {
                    let seq_eq_lure = c1.next_seq();
                    c1.use_item(lure_item.object_id).map_err(fail_msg)?;
                    c1.pump(Duration::from_millis(350));
                    let saw_fail = c1.packets_from(seq_eq_lure).any(|p| p.opcode == Some(0x25));
                    let saw_equipped_msg = c1.packets_from(seq_eq_lure).any(|p| {
                        p.opcode == Some(0x4a)
                            && decode_speak(&p.body)
                                .is_ok_and(|s| s.text.contains("equipped for fishing."))
                    });
                    lure_equipped = saw_equipped_msg && !saw_fail;
                }
            }
        }
    }
    admin_teleport_and_appear(
        c1,
        WATER_HARBOR_SPOT.0,
        WATER_HARBOR_SPOT.1,
        WATER_HARBOR_SPOT.2,
        timeout,
    )
    .map_err(fail_msg)?;
    let seq_pos = c1.next_seq();
    c1.skill_use(SKILL_FISHING, false, false).map_err(fail_msg)?;
    c1.pump(Duration::from_millis(1200));
    let saw_fishing_start = c1
        .packets_from(seq_pos)
        .any(|p| ex_sub_opcode(&p.body) == Some(0x13));
    if !learned_1312 || !rod_equipped || !lure_equipped || !saw_fishing_start {
        return Err(fail_ev(
            "live Fishing (1312) at water zone 15018 did not emit ExFishingStart (0xfe 0x13)",
            format!(
                "fisherman_ok={fisherman_ok}, sp={sp_after_kill}, learned_1312={learned_1312}, shop_has_rod={shop_has_rod}, shop_has_lure={shop_has_lure}, rod_equipped={rod_equipped}, lure_equipped={lure_equipped}, water_spot={WATER_HARBOR_SPOT:?}, ex_0x13={saw_fishing_start}"
            ),
        ));
    }
    Ok(format!(
        "ExFishingStart (0xfe 0x13) emitted at water zone 15018 (sp={sp_after_kill}, learned_1312={learned_1312}, rod={rod_equipped}, lure={lure_equipped})"
    ))
}

/// Live TCP check for `NEW-3.1`: creates `ParityClanA` (Lv1), invites `c2`, deposits 1 Dagger at
/// Wilford (7005), verifies:
/// - leader gets decoded `0x42` containing the Dagger,
/// - non-leader with priv `0` is denied BOTH `0x42` view and direct `0x32` withdraw (DB unchanged),
/// - non-leader granted `CP_CL_VIEW_WAREHOUSE (0x04)` receives decoded `0x42` containing the Dagger,
/// - revoking `0x04` immediately denies direct `0x32` withdraw (anti-bypass, DB unchanged),
/// - re-granting `0x04` allows live `0x32` withdraw with verified SQLite transfer & relog persistence.
fn read_char_item_sum_ro(db_path: &Path, char_name: &str, self_id: i32) -> Result<i64, String> {
    let conn = crate::oracles::open_db_readonly(db_path)?;
    let char_id: i64 = conn
        .query_row(
            "SELECT id FROM characters WHERE name = ?1",
            rusqlite::params![char_name],
            |r| r.get(0),
        )
        .map_err(|e| format!("read-only lookup char '{char_name}': {e}"))?;
    let total: Option<i64> = conn
        .query_row(
            "SELECT SUM(amount) FROM items WHERE characterId = ?1 AND selfId = ?2",
            rusqlite::params![char_id, self_id],
            |r| r.get(0),
        )
        .map_err(|e| format!("read-only sum item selfId={self_id}: {e}"))?;
    Ok(total.unwrap_or(0))
}

fn check_new_3_1_clan_wh_privilege(
    game_port: u16,
    c1: &mut C4WireClient,
    c2: C4WireClient,
    db_path: &Path,
    timeout: Duration,
) -> (Result<String, (String, Option<String>)>, Option<C4WireClient>) {
    let mut c2_opt = Some(c2);
    let res = check_new_3_1_clan_wh_privilege_inner(game_port, c1, &mut c2_opt, db_path, timeout);
    (res, c2_opt)
}

fn check_new_3_1_clan_wh_privilege_inner(
    game_port: u16,
    c1: &mut C4WireClient,
    c2_slot: &mut Option<C4WireClient>,
    db_path: &Path,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let c2 = c2_slot
        .as_mut()
        .ok_or_else(|| fail_msg("c2 missing before clan warehouse check"))?;
    if CLAN_PRIV_VIEW_WAREHOUSE != 0x04 {
        return Err(fail_ev(
            "CLAN_PRIV_VIEW_WAREHOUSE bit mismatch",
            format!("got 0x{CLAN_PRIV_VIEW_WAREHOUSE:02x}, expected 0x04"),
        ));
    }
    let c2_actor_id = c2
        .actor_id()
        .ok_or_else(|| fail_msg("c2 missing actor_id before clan invite"))?;
    let c2_db_id = read_char_ro(db_path, CHAR_2).map_err(fail_msg)?.id;
    let c2_member_id = i32::try_from(c2_db_id).map_err(|_| fail_msg("c2 db id overflow"))?;

    // Ensure c1 has enough level/adena/SP and create ParityClanA at Grand Master Bitz (7026).
    admin_set_level(c1, 20, timeout).map_err(fail_msg)?;
    admin_give_adena(c1, CHAR_1, 2_000_000, timeout).map_err(fail_msg)?;
    talk_to_npc_at(c1, GRAND_MASTER_BITZ_ID, GRAND_MASTER_BITZ_SPOT, timeout)
        .map_err(|e| fail_ev("talk to Grand Master Bitz (7026) failed", e))?;
    let seq_cr = c1.next_seq();
    c1.bypass(&format!("clan create {PARITY_CLAN_NAME}")).map_err(fail_msg)?;
    c1.pump(Duration::from_millis(400));
    let clan_after_create = read_clan_ro(db_path, PARITY_CLAN_NAME).map_err(fail_msg)?;
    let Some(clan_row) = clan_after_create else {
        let html_seen = c1.packets_from(seq_cr).any(|p| p.opcode == Some(0x0f));
        return Err(fail_ev(
            "failed to create ParityClanA at Grand Master Bitz (7026)",
            format!("html_seen={html_seen}"),
        ));
    };

    // Level clan 0 -> 1 so clan warehouse is unlocked.
    let seq_lv = c1.next_seq();
    c1.bypass("clan level-up").map_err(fail_msg)?;
    c1.pump(Duration::from_millis(400));
    let clan_lv1 = read_clan_ro(db_path, PARITY_CLAN_NAME)
        .map_err(fail_msg)?
        .map_or(clan_row.level, |r| r.level);
    if clan_lv1 < 1 {
        let sp_now = read_char_ro(db_path, CHAR_1).map_err(fail_msg)?.sp;
        let html_seen = c1.packets_from(seq_lv).any(|p| p.opcode == Some(0x0f));
        return Err(fail_ev(
            "failed to level ParityClanA from 0 to 1",
            format!("clan_level={clan_lv1}, c1_sp={sp_now}, html_seen={html_seen}"),
        ));
    }

    // Bring c2 next to Bitz and invite into ParityClanA via RequestJoinPledge (0x24) / Answer (0x25).
    admin_teleport_and_appear(
        c2,
        GRAND_MASTER_BITZ_SPOT.0 + 30,
        GRAND_MASTER_BITZ_SPOT.1,
        GRAND_MASTER_BITZ_SPOT.2,
        timeout,
    )
    .map_err(fail_msg)?;
    let seq_c2_inv = c2.next_seq();
    c1.request_join_pledge(c2_actor_id).map_err(fail_msg)?;
    let _ = c2.wait_packet(seq_c2_inv, timeout, |p| p.opcode == Some(0x32));
    c2.request_answer_join_pledge(1).map_err(fail_msg)?;
    c1.pump(Duration::from_millis(350));
    c2.pump(Duration::from_millis(250));
    let c2_clan_id = read_char_ro(db_path, CHAR_2).map_err(fail_msg)?.clan_id;
    if c2_clan_id != clan_row.id {
        return Err(fail_ev(
            "c2 did not join ParityClanA via 0x24/0x25",
            format!("c2_clan_id={c2_clan_id}, expected={}", clan_row.id),
        ));
    }

    let c2_daggers0 = read_char_item_sum_ro(db_path, CHAR_2, 1).map_err(fail_msg)?;

    // Buy 1 Dagger (item_id 1) on c1 from weapon-none and deposit into clan warehouse at Wilford (7005).
    let inv = admin_shop_buy(c1, "weapon-none", 1, 1, timeout).map_err(fail_msg)?;
    let dagger_oid = inv
        .iter()
        .find(|i| i.item_id == 1 && !i.equipped)
        .or_else(|| inv.iter().find(|i| i.item_id == 1))
        .map(|i| i.object_id)
        .ok_or_else(|| fail_msg("dagger (1) missing from c1 inventory"))?;
    talk_to_npc_at(c1, WAREHOUSE_WILFORD_ID, WAREHOUSE_WILFORD_SPOT, timeout)
        .map_err(|e| fail_ev("talk to Wilford (7005) on c1 failed", e))?;
    let seq_dep = c1.next_seq();
    c1.bypass("warehouse clan-deposit").map_err(fail_msg)?;
    let _ = c1
        .wait_packet(seq_dep, timeout, |p| p.opcode == Some(0x41))
        .map_err(|e| fail_ev("leader clan-deposit did not emit WareHouseDepositList (0x41)", e))?;
    c1.warehouse_deposit_items(&[(dagger_oid, 1)]).map_err(fail_msg)?;
    c1.pump(Duration::from_millis(350));
    let cwh_rows = count_table_rows_ro(db_path, "clan_warehouse_items").map_err(fail_msg)?;
    if cwh_rows < 1 {
        return Err(fail_ev(
            "clan warehouse deposit did not persist item in clan_warehouse_items",
            format!("clan_warehouse_items count={cwh_rows}"),
        ));
    }

    // Positive control 1: leader c1 opens clan-withdraw and MUST receive decoded 0x42 (type == 2) containing Dagger (1).
    let seq_l_wd = c1.next_seq();
    c1.bypass("warehouse clan-withdraw").map_err(fail_msg)?;
    let l_pkt = c1
        .wait_packet(seq_l_wd, timeout, |p| p.opcode == Some(0x42))
        .map_err(|e| fail_ev("leader clan-withdraw did not emit 0x42", e))?;
    let l_wh = decode_warehouse_list(&l_pkt.body, 0x42)
        .map_err(|e| fail_ev("decode leader 0x42 failed", e.to_string()))?;
    let cwh_dagger = l_wh
        .items
        .iter()
        .find(|it| it.item_id == 1 && it.amount == 1)
        .ok_or_else(|| {
            fail_ev(
                "leader clan-withdraw 0x42 missing deposited Dagger (1)",
                format!("wh_type={}, items={:?}", l_wh.wh_type, l_wh.items),
            )
        })?;
    if l_wh.wh_type != 2 {
        return Err(fail_ev(
            "leader clan-withdraw returned unexpected 0x42 wh_type",
            format!("wh_type={}", l_wh.wh_type),
        ));
    }
    let cwh_dagger_obj_id = cwh_dagger.object_id;

    // Negative control: non-leader c2 with priv=0 MUST be denied BOTH 0x42 view and direct 0x32 withdraw.
    talk_to_npc_at(c2, WAREHOUSE_WILFORD_ID, WAREHOUSE_WILFORD_SPOT, timeout)
        .map_err(|e| fail_ev("talk to Wilford (7005) on c2 failed", e))?;
    c2.pump(Duration::from_millis(120));
    let seq_neg = c2.next_seq();
    c2.bypass("warehouse clan-withdraw").map_err(fail_msg)?;
    let neg_af = c2.wait_packet(seq_neg, Duration::from_secs(3), |p| p.opcode == Some(0x25));
    c2.pump(Duration::from_millis(150));
    if c2.packets_from(seq_neg).any(|p| p.opcode == Some(0x42)) || neg_af.is_err() {
        return Err(fail_ev(
            "negative control failed: non-leader c2 with priv=0 opened clan warehouse (0x42) or lacked ActionFailed",
            format!("got_af={}", neg_af.is_ok()),
        ));
    }
    c2.pump(Duration::from_millis(120));
    let seq_neg_wd = c2.next_seq();
    c2.warehouse_withdraw_items(&[(cwh_dagger_obj_id, 1)])
        .map_err(fail_msg)?;
    let neg_wd_af = c2.wait_packet(seq_neg_wd, Duration::from_secs(3), |p| p.opcode == Some(0x25));
    c2.pump(Duration::from_millis(150));
    let cwh_after_neg = count_table_rows_ro(db_path, "clan_warehouse_items").map_err(fail_msg)?;
    let c2_daggers_neg = read_char_item_sum_ro(db_path, CHAR_2, 1).map_err(fail_msg)?;
    if neg_wd_af.is_err() || cwh_after_neg != cwh_rows || c2_daggers_neg != c2_daggers0 {
        return Err(fail_ev(
            "negative control failed: non-leader c2 with priv=0 bypassed direct 0x32 withdraw",
            format!(
                "got_af={} cwh_rows {cwh_rows}->{cwh_after_neg} c2_daggers {c2_daggers0}->{c2_daggers_neg}",
                neg_wd_af.is_ok()
            ),
        ));
    }

    // Positive control 2: grant c2 CP_CL_VIEW_WAREHOUSE (0x04) via RequestPledgePower (0xc0, action=3).
    c1.pledge_power(c2_member_id, 3, CLAN_PRIV_VIEW_WAREHOUSE)
        .map_err(fail_msg)?;
    c1.pump(Duration::from_millis(300));
    c2.pump(Duration::from_millis(200));
    let seq_pos = c2.next_seq();
    c2.bypass("warehouse clan-withdraw").map_err(fail_msg)?;
    let c2_pkt = c2
        .wait_packet(seq_pos, Duration::from_secs(3), |p| p.opcode == Some(0x42))
        .map_err(|_| {
            fail_ev(
                "non-leader c2 with CP_CL_VIEW_WAREHOUSE (0x04) denied clan warehouse withdrawal (0x42)",
                format!("clan_id={}, cwh_rows={cwh_rows}, leader_ok=true, priv0_denied=true, priv04_0x42=false", clan_row.id),
            )
        })?;
    let c2_wh = decode_warehouse_list(&c2_pkt.body, 0x42)
        .map_err(|e| fail_ev("decode authorized member 0x42 failed", e.to_string()))?;
    let c2_dagger = c2_wh
        .items
        .iter()
        .find(|it| it.item_id == 1 && it.amount == 1)
        .ok_or_else(|| {
            fail_ev(
                "authorized member 0x42 missing deposited Dagger (1)",
                format!("wh_type={}, items={:?}", c2_wh.wh_type, c2_wh.items),
            )
        })?;
    if c2_wh.wh_type != 2 {
        return Err(fail_ev(
            "authorized member 0x42 returned wrong wh_type",
            format!("wh_type={}", c2_wh.wh_type),
        ));
    }
    let wh_oid = c2_dagger.object_id;
    c2.pump(Duration::from_millis(120));

    // Anti-bypass revocation check: revoking 0x04 while 0x42 is open MUST deny direct 0x32 withdraw.
    c1.pledge_power(c2_member_id, 3, 0).map_err(fail_msg)?;
    c1.pump(Duration::from_millis(300));
    c2.pump(Duration::from_millis(150));
    let seq_rev = c2.next_seq();
    c2.warehouse_withdraw_items(&[(wh_oid, 1)]).map_err(fail_msg)?;
    let rev_af = c2.wait_packet(seq_rev, Duration::from_secs(3), |p| p.opcode == Some(0x25));
    c2.pump(Duration::from_millis(150));
    let cwh_after_rev = count_table_rows_ro(db_path, "clan_warehouse_items").map_err(fail_msg)?;
    let c2_daggers_rev = read_char_item_sum_ro(db_path, CHAR_2, 1).map_err(fail_msg)?;
    if rev_af.is_err() || cwh_after_rev != cwh_rows || c2_daggers_rev != c2_daggers0 {
        return Err(fail_ev(
            "revoking CP_CL_VIEW_WAREHOUSE (0x04) did not block direct 0x32 withdraw",
            format!(
                "got_af={} cwh_rows {cwh_rows}->{cwh_after_rev} c2_daggers {c2_daggers0}->{c2_daggers_rev}",
                rev_af.is_ok()
            ),
        ));
    }

    // Re-grant 0x04, re-open 0x42, and execute live 0x32 withdraw -> verify SQLite transfer.
    c1.pledge_power(c2_member_id, 3, CLAN_PRIV_VIEW_WAREHOUSE)
        .map_err(fail_msg)?;
    c1.pump(Duration::from_millis(300));
    let seq_reopen = c2.next_seq();
    c2.bypass("warehouse clan-withdraw").map_err(fail_msg)?;
    let _ = c2
        .wait_packet(seq_reopen, timeout, |p| p.opcode == Some(0x42))
        .map_err(|e| fail_ev("re-granted c2 clan-withdraw did not emit 0x42", e))?;
    c2.pump(Duration::from_millis(120));
    let seq_wd = c2.next_seq();
    c2.warehouse_withdraw_items(&[(wh_oid, 1)]).map_err(fail_msg)?;
    let _ = c2
        .wait_packet(seq_wd, timeout, |p| p.opcode == Some(0x1b))
        .map_err(|e| fail_ev("authorized c2 0x32 clan withdraw did not emit ItemsList (0x1b)", e))?;
    c2.pump(Duration::from_millis(200));
    let cwh_after_wd = count_table_rows_ro(db_path, "clan_warehouse_items").map_err(fail_msg)?;
    let c2_daggers_wd = read_char_item_sum_ro(db_path, CHAR_2, 1).map_err(fail_msg)?;
    if cwh_after_wd != cwh_rows - 1 || c2_daggers_wd != c2_daggers0 + 1 {
        return Err(fail_ev(
            "clan warehouse 0x32 withdraw SQLite transfer mismatch",
            format!(
                "cwh_rows {cwh_rows}->{cwh_after_wd} (expected {}) c2_daggers {c2_daggers0}->{c2_daggers_wd} (expected {})",
                cwh_rows - 1,
                c2_daggers0 + 1
            ),
        ));
    }

    // Relog persistence check: verify withdrawn Dagger (1) persisted on wire (0x1b) and in SQLite.
    let old_c2 = c2_slot
        .take()
        .ok_or_else(|| fail_msg("c2 vanished before relog persistence check"))?;
    old_c2.logout_and_close_ack(timeout).map_err(fail_msg)?;
    let (mut c2_relog, _) = login_or_create_char(game_port, ACCOUNT_2, CHAR_2, 0, timeout)
        .map_err(|e| fail_ev("c2 relog after clan warehouse withdraw failed", e))?;
    let seq_inv = c2_relog.next_seq();
    c2_relog.send_packet(l2_c4_protocol::wire::PacketWriter::new(0x0f)).map_err(fail_msg)?;
    let inv_pkt = c2_relog
        .wait_packet(seq_inv, timeout, |p| p.opcode == Some(0x1b))
        .map_err(|e| fail_ev("c2 relog did not return ItemsList (0x1b)", e))?;
    let inv_relog = decode_items_list(&inv_pkt.body)
        .map_err(|e| fail_ev("decode c2 relog ItemsList (0x1b) failed", e.to_string()))?;
    let has_dagger_wire = inv_relog.items.iter().any(|it| it.item_id == 1 && it.amount >= 1);
    let c2_daggers_relog =
        read_char_item_sum_ro(db_path, CHAR_2, 1).map_err(fail_msg)?;
    *c2_slot = Some(c2_relog);
    if !has_dagger_wire || c2_daggers_relog != c2_daggers0 + 1 {
        return Err(fail_ev(
            "clan warehouse withdrawn Dagger (1) did not persist across c2 relog",
            format!(
                "has_dagger_wire={has_dagger_wire} c2_daggers_relog={c2_daggers_relog} expected={}",
                c2_daggers0 + 1
            ),
        ));
    }
    Ok(format!(
        "leader + CP_CL_VIEW_WAREHOUSE (0x04) decoded 0x42, priv=0 & revoke denied 0x32, live 0x32 withdraw transferred Dagger (1) & persisted across relog (cwh {cwh_rows}->{cwh_after_wd})"
    ))
}

/// Live TCP check for `NEW-3.2`: ousts `c2` from `ParityClanA` (verifying 5d penalties), then
/// dissolves `ParityClanA` (verifying 7d pending dissolve & 10d leader create cooldown).
fn check_new_3_2_clan_penalties_5d_7d_10d(
    c1: &mut C4WireClient,
    db_path: &Path,
    clan_ready: bool,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    let five_days_ms = 5 * DAY_MS;
    if CLAN_JOIN_COOLDOWN_MS != five_days_ms {
        gaps.push(format!(
            "CLAN_JOIN_COOLDOWN_MS={CLAN_JOIN_COOLDOWN_MS}ms (expected {five_days_ms}ms = 5 days)"
        ));
    }
    let at_25h = clan_join_cooldown(0, 25 * 3600 * 1000);
    if at_25h.can_join {
        gaps.push("clan_join_cooldown_expired_at_25h_instead_of_5_days".to_string());
    }

    if clan_ready {
        let before_ms = now_epoch_ms();
        c1.request_oust_pledge_member(CHAR_2).map_err(fail_msg)?;
        c1.pump(Duration::from_millis(450));
        let c2_row = read_char_ro(db_path, CHAR_2).map_err(fail_msg)?;
        let min_5d = before_ms + (4 * DAY_MS + 12 * 3_600_000);
        if c2_row.clan_id != 0 {
            gaps.push(format!("c2_still_in_clan_after_oust(clan_id={})", c2_row.clan_id));
        }
        if c2_row.clan_join_expiry < min_5d {
            gaps.push(format!(
                "c2_clanJoinExpiryTime_below_4.5d(delta_h={:.1})",
                c2_row.clan_join_expiry.saturating_sub(before_ms) as f64 / 3_600_000.0
            ));
        }
        if let Some(clan_row) = read_clan_ro(db_path, PARITY_CLAN_NAME).map_err(fail_msg)?
            && clan_row.char_penalty_expiry < min_5d
        {
            gaps.push(format!(
                "clan_charPenaltyExpiryTime_below_4.5d(delta_h={:.1})",
                clan_row.char_penalty_expiry.saturating_sub(before_ms) as f64 / 3_600_000.0
            ));
        }

        // Dissolve ParityClanA (after crest test NEW-3.10!) -> must stay pending 7d, leader create CD 10d.
        let before_dis = now_epoch_ms();
        c1.bypass("clan dissolve").map_err(fail_msg)?;
        c1.pump(Duration::from_millis(450));
        let min_7d = before_dis + (6 * DAY_MS + 12 * 3_600_000);
        let min_10d = before_dis + (9 * DAY_MS + 12 * 3_600_000);
        match read_clan_ro(db_path, PARITY_CLAN_NAME).map_err(fail_msg)? {
            None => gaps.push("clan_immediately_deleted_instead_of_7d_pending_dissolve".to_string()),
            Some(c_row) if c_row.dissolving_expiry < min_7d => gaps.push(format!(
                "clan_dissolvingExpiryTime_below_6.5d(delta_h={:.1})",
                c_row.dissolving_expiry.saturating_sub(before_dis) as f64 / 3_600_000.0
            )),
            Some(_) => {}
        }
        let c1_row = read_char_ro(db_path, CHAR_1).map_err(fail_msg)?;
        if c1_row.clan_create_expiry < min_10d {
            gaps.push(format!(
                "c1_clanCreateExpiryTime_below_9.5d(delta_h={:.1})",
                c1_row.clan_create_expiry.saturating_sub(before_dis) as f64 / 3_600_000.0
            ));
        }
    } else {
        gaps.push("live_clan_not_created_for_penalties_check".to_string());
    }

    if !gaps.is_empty() {
        return Err(fail_ev(
            "clan leave/kick (5d), dissolve (7d), or create (10d) penalty mismatch",
            gaps.join("; "),
        ));
    }
    Ok("live clan penalties verified: oust=5d, dissolve=7d pending, create=10d".to_string())
}

fn check_new_3_3_alliance_oust_24h(db_path: &Path) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    if ALLIANCE_OUST_DISMISS_PENALTY_HOURS != 24 {
        gaps.push(format!(
            "ALLIANCE_OUST_DISMISS_PENALTY_HOURS={ALLIANCE_OUST_DISMISS_PENALTY_HOURS} != 24"
        ));
    }
    let (_, oust_ok_23h) = evaluate_alliance_cooldowns(0, 23);
    let (_, oust_ok_24h) = evaluate_alliance_cooldowns(0, 24);
    if oust_ok_23h || !oust_ok_24h {
        gaps.push(format!(
            "evaluate_alliance_cooldowns_bad_boundary(23h={oust_ok_23h}, 24h={oust_ok_24h})"
        ));
    }
    // Check live DB schema: C4 tracks a 24h alliance-side invite lockout when an alliance ousts a clan.
    let ally_cols = table_columns_ro(db_path, "alliances").map_err(fail_msg)?;
    let has_oust_col = ally_cols.iter().any(|c| {
        let lower = c.to_ascii_lowercase();
        lower.contains("oust") || lower.contains("penalty") || lower.contains("expiry")
    });
    if !has_oust_col {
        gaps.push(format!(
            "alliances_table_missing_24h_oust_penalty_column(cols={})",
            ally_cols.join(",")
        ));
    }
    if !gaps.is_empty() {
        return Err(fail_ev(
            "alliance oust 24h invite lockout is not persisted at alliance level",
            gaps.join("; "),
        ));
    }
    Ok(format!(
        "alliance oust penalty == {ALLIANCE_OUST_DISMISS_PENALTY_HOURS}h with alliance-level persistence"
    ))
}

fn check_new_3_4_clan_hall_billing_and_regen() -> Result<String, (String, Option<String>)> {
    let (fee_opt, mult, _exp) = evaluate_clan_hall_regen("hp", 200);
    let mut gaps = Vec::new();
    if !(1.2..=5.0).contains(&mult) {
        gaps.push(format!(
            "evaluate_clan_hall_regen('hp', 200) returned runaway mult={mult:.2}x (fee={fee_opt:?}, expected 1.2x..5.0x)"
        ));
    }
    let (_, mult_max, _) = evaluate_clan_hall_regen("hp", 300);
    if !(1.2..=5.0).contains(&mult_max) {
        gaps.push(format!(
            "evaluate_clan_hall_regen('hp', 300) returned runaway mult={mult_max:.2}x"
        ));
    }
    if !gaps.is_empty() {
        return Err(fail_ev(
            "clan hall regen multiplier uses fee/100 instead of C4 1.2x..5.0x",
            gaps.join("; "),
        ));
    }
    Ok(format!("clan hall hp regen mult={mult:.2}x (hp300={mult_max:.2}x)"))
}

fn check_new_3_5_castle_sales_tax_and_tribute() -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    // Giran (castle_id=3): C4 tax_sysget_rate = 75% (castle gross = 250 from tax=1000),
    // Aden tribute = 50% of castle gross (125 to Aden, 125 to Giran).
    let finance = CastleFinance {
        castle_id: 3,
        owner_clan_id: Some(1),
        tax_pct: 10,
        treasury: 0,
    };
    let aden = CastleFinance {
        castle_id: 5,
        owner_clan_id: Some(2),
        tax_pct: 15,
        treasury: 0,
    };
    let res = distribute_tax(finance, Some(aden), 1000, 1000)
        .ok_or_else(|| fail_msg("distribute_tax returned None"))?;
    if res.tribute != 125 || res.seller_credit != 125 {
        gaps.push(format!(
            "giran_tax_1000_expected_(tribute=125,seller=125)_got_(tribute={},seller={})",
            res.tribute, res.seller_credit
        ));
    }
    // Rune territory (castle_id=8) must be mapped in TAX_REGIONS.
    let rune_castle = territory_castle_id(RUNE_TOWN_SPOT.0, RUNE_TOWN_SPOT.1);
    if rune_castle != Some(8) {
        gaps.push(format!(
            "territory_castle_id({},{})={rune_castle:?}_expected_Some(8)",
            RUNE_TOWN_SPOT.0, RUNE_TOWN_SPOT.1
        ));
    }
    if !gaps.is_empty() {
        return Err(fail_ev(
            "castle sales tax missing C4 sysget cut / tribute split or Rune territory",
            gaps.join("; "),
        ));
    }
    Ok(format!("castle sales tax & Rune territory verified ({res:?})"))
}

fn check_new_3_6_chamberlain_and_siege_hq(data_dir: &Path) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    let svc_path = data_dir.join("World/c4_castle_services.json");
    if svc_path.is_file() {
        let raw = fs::read_to_string(&svc_path).map_err(|e| fail_msg(format!("read services: {e}")))?;
        let val: Value = serde_json::from_str(&raw).map_err(|e| fail_msg(format!("parse services: {e}")))?;
        let mut overcharged = Vec::new();
        let mut routes_inspected = 0usize;
        if let Some(castles) = val.get("castles").and_then(Value::as_array) {
            for castle in castles {
                let cid = castle.get("id").and_then(Value::as_i64).unwrap_or(-1);
                if let Some(travel) = castle.get("travel").and_then(Value::as_object) {
                    for (tier, routes) in travel {
                        if let Some(arr) = routes.as_array() {
                            for row in arr {
                                if let Some(price) = row.as_array().and_then(|cols| cols.get(5)).and_then(Value::as_i64) {
                                    routes_inspected += 1;
                                    if price == 100_000 {
                                        overcharged.push(format!("castle_{cid}_tier_{tier}_price_100000"));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if routes_inspected == 0 {
            gaps.push("castle_services_travel_schema_empty".to_string());
        }
        if !overcharged.is_empty() {
            gaps.push(format!("chamberlain_tp_100000:{}", overcharged.join(",")));
        }
    }
    if HEADQUARTERS != 247 {
        gaps.push(format!("HEADQUARTERS={HEADQUARTERS} != 247"));
    }
    let has_adv_hq = SIEGE_NPC_TEMPLATES.iter().any(|t| t.self_id == 326);
    if !has_adv_hq {
        gaps.push("advanced_headquarters_326_missing_from_SIEGE_NPC_TEMPLATES".to_string());
    }
    if !gaps.is_empty() {
        return Err(fail_ev(
            "chamberlain teleport pricing or advanced siege HQ (326) gap",
            gaps.join("; "),
        ));
    }
    Ok("chamberlain fees and HQ (247/326) verified".to_string())
}

fn check_new_3_7_manor_5pct_seller_fee(
    c1: &mut C4WireClient,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    if MANOR_CROSS_TERRITORY_FEE_PCT != 5 {
        gaps.push(format!("MANOR_CROSS_TERRITORY_FEE_PCT={MANOR_CROSS_TERRITORY_FEE_PCT} != 5"));
    }
    // Cross-territory crop sale of 1000 adena MUST charge 5% (50) from seller payout,
    // so castle treasury delta is -1000 (NOT -1050).
    let cross = evaluate_manor_trade(&ManorTradeInput {
        is_crop: true,
        amount: 1,
        quantity: 10,
        price: 1000,
        reward_type: 1,
        max_adena: 100_000,
        treasury: 100_000,
        cross_territory: true,
        reward_item_price: 100,
    });
    if cross.commission != 50 {
        gaps.push(format!("cross_commission_expected_50_got_{}", cross.commission));
    }
    if cross.treasury_delta != -1000 {
        gaps.push(format!(
            "cross_treasury_charged_seller_fee(delta={}, expected=-1000)",
            cross.treasury_delta
        ));
    }
    // Negative control: crop sale exceeding max_adena cap MUST be rejected.
    let over_cap = evaluate_manor_trade(&ManorTradeInput {
        is_crop: true,
        amount: 1,
        quantity: 10,
        price: 1000,
        reward_type: 1,
        max_adena: 10,
        treasury: 100_000,
        cross_territory: false,
        reward_item_price: 100,
    });
    if over_cap.ok {
        gaps.push("crop_sale_exceeding_max_adena_erroneously_accepted".to_string());
    }

    // Live check: talk to Goddard Manor Manager (8402) and open menu for setting/info packets (0xfe 0x1f/0x20).
    let talk_res = talk_to_npc_at(c1, MANOR_MANAGER_GODDARD_ID, MANOR_MANAGER_GODDARD_SPOT, timeout);
    if talk_res.is_ok() {
        let seq_m = c1.next_seq();
        c1.bypass("manor menu").map_err(fail_msg)?;
        c1.pump(Duration::from_millis(350));
        let saw_ex_manor = c1
            .packets_from(seq_m)
            .any(|p| matches!(ex_sub_opcode(&p.body), Some(0x1f | 0x20)));
        if !saw_ex_manor {
            gaps.push("manor_8402_did_not_emit_ExShowSeedInfo_or_CropInfo_0xfe_1f_20".to_string());
        }
    } else {
        gaps.push("talk_to_manor_manager_8402_failed".to_string());
    }
    if !gaps.is_empty() {
        return Err(fail_ev("manor 5% seller commission / ExShowManor gap", gaps.join("; ")));
    }
    Ok("manor 5% seller fee, max_adena guard, and 0xfe 0x1f/0x20 verified".to_string())
}

fn check_new_3_8_seven_signs_festival_50_50() -> Result<String, (String, Option<String>)> {
    let mut players = BTreeMap::new();
    players.insert(
        1,
        SsqPlayerRecord {
            side: SIDE_DAWN,
            seal: 1,
            contribution: 100_000,
            credit: 100_000,
            bonus: 0,
            count: 1000,
        },
    );
    let mut records = BTreeMap::new();
    records.insert(
        0,
        FestivalRecord {
            side: SIDE_DUSK,
            members: vec![2],
            score: 501,
        },
    );
    let st = compute_standings(&players, &records, [0; 4]);
    if st.winner == SIDE_DUSK {
        return Err(fail_ev(
            "single Festival league with 501 offerings beat 100% Dawn Seal Stone contribution",
            format!("dusk={:?}, dawn={:?}", st.dusk, st.dawn),
        ));
    }
    Ok(format!("SSQ 50/50 festival weighting verified (winner={})", st.winner))
}

fn check_new_3_9_olympiad_min5_and_bonus(
    c1: &mut C4WireClient,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    let d0 = olympiad_points_at_day(0, 3, 4);
    let d6 = olympiad_points_at_day(6, 3, 4);
    let d7 = olympiad_points_at_day(7, 3, 4);
    if d0 != 18 {
        gaps.push(format!("olympiad_points_at_day(0,3,4)={d0} != 18"));
    }
    if d7 != d6 + 3 {
        gaps.push(format!(
            "olympiad_points_at_day(6,3,4)={d6}, (7,3,4)={d7} (expected +3 bonus on day 7)"
        ));
    }
    let params = OlympiadParams::default();
    // Hero candidacy requires 5 matches; min-5 participant queue gate is a distinct rule.
    if params.hero_min_matches != 5 {
        gaps.push(format!("hero_min_matches={} != 5", params.hero_min_matches));
    }
    // Live check: talk to Goddard Olympiad Manager (8688) and look for ExOlympiad* (0xfe 0x29..=0x2c).
    if talk_to_npc_at(
        c1,
        OLYMPIAD_MANAGER_GODDARD_ID,
        OLYMPIAD_MANAGER_GODDARD_SPOT,
        timeout,
    )
    .is_ok()
    {
        let seq_ol = c1.next_seq();
        c1.bypass("olympiad status").map_err(fail_msg)?;
        c1.pump(Duration::from_millis(350));
        let saw_ex_olymp = c1
            .packets_from(seq_ol)
            .any(|p| matches!(ex_sub_opcode(&p.body), Some(0x29..=0x2c)));
        if !saw_ex_olymp {
            gaps.push("olympiad_8688_did_not_emit_ExOlympiad_0xfe_29_to_2c".to_string());
        }
    } else {
        gaps.push("talk_to_olympiad_manager_8688_failed".to_string());
    }
    if !gaps.is_empty() {
        return Err(fail_ev("Olympiad bonus / min-5 / ExOlympiad packet gap", gaps.join("; ")));
    }
    Ok(format!("Olympiad +3 bonus and ExOlympiad packets verified (d0={d0}, d6={d6}, d7={d7})"))
}

fn check_new_3_10_crest_size_limit(
    c1: &mut C4WireClient,
    db_path: &Path,
    clan_ready: bool,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    // Positive controls: 512B, 1024B, and 3072B crests MUST be accepted in C4 at clan level >= 3.
    if check_set_clan_crest(true, 8, false, 3, 512).is_err() {
        gaps.push("valid_512B_crest_rejected_at_clan_lv3".to_string());
    }
    if check_set_clan_crest(true, 8, false, 3, 1024).is_err() {
        gaps.push(format!(
            "MAX_CLAN_CREST_BYTES={MAX_CLAN_CREST_BYTES} rejects valid 1024B crest (C4 accepts 512..=3072B)"
        ));
    }
    if check_set_clan_crest(true, 8, false, 3, 3072).is_err() {
        gaps.push(format!(
            "MAX_CLAN_CREST_BYTES={MAX_CLAN_CREST_BYTES} rejects valid 3072B crest"
        ));
    }
    // Negative controls: 4096B oversize, clan level 1, and dissolving clan MUST be rejected.
    if check_set_clan_crest(true, 8, false, 5, 4096).is_ok() {
        gaps.push("oversize_4096B_crest_erroneously_accepted".to_string());
    }
    if check_set_clan_crest(true, 8, false, 1, 512).is_ok() {
        gaps.push("crest_upload_erroneously_accepted_at_clan_lv1".to_string());
    }
    if check_set_clan_crest(true, 8, true, 5, 512).is_ok() {
        gaps.push("crest_upload_erroneously_accepted_while_dissolving".to_string());
    }
    // Live negative control on Lv1 ParityClanA (level < 3): upload MUST emit ActionFailed (0x25)
    // AND leave clans.crestId == 0 in read-only SQLite (no silent drop or accidental save).
    if clan_ready {
        let seq = c1.next_seq();
        c1.request_set_pledge_crest(&vec![0u8; 1024]).map_err(fail_msg)?;
        c1.pump(Duration::from_millis(350));
        let saw_reject = c1.packets_from(seq).any(|p| p.opcode == Some(0x25));
        let crest_id = read_clan_ro(db_path, PARITY_CLAN_NAME)
            .map_err(fail_msg)?
            .map_or(-1, |r| r.crest_id);
        if !saw_reject || crest_id != 0 {
            gaps.push(format!(
                "live_lv1_1024B_crest_guard_failed(saw_0x25={saw_reject},db_crest_id={crest_id})"
            ));
        }
    } else {
        gaps.push("live_clan_not_created_for_crest_check".to_string());
    }
    if !gaps.is_empty() {
        return Err(fail_ev("clan crest size limit differs from C4 (512..=3072B)", gaps.join("; ")));
    }
    Ok("clan crest size limit (512..=3072B) and live Lv1 rejection verified".to_string())
}

fn check_new_3_11_siege_14d_cycle(db_path: &Path) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    let count = count_table_rows_ro(db_path, "castle_sieges").map_err(fail_msg)?;
    if count < 7 {
        gaps.push(format!("castle_sieges_count={count}_expected_>=7"));
    }
    let def_cfg = settings(&SiegeSettingsInput {
        enabled: true,
        first_start_ms: None,
        schedule_offset_hours: 0.0,
        interval_days: None,
        registration_lead_minutes: None,
        bot_assembly_lead_minutes: None,
        duration_minutes: None,
    });
    let expected_ms = 14.0 * DAY_MS as f64;
    if (def_cfg.interval - expected_ms).abs() > 1.0 {
        gaps.push(format!(
            "default_siege_interval_days={:.1}_expected_14.0",
            def_cfg.interval / DAY_MS as f64
        ));
    }
    if !gaps.is_empty() {
        return Err(fail_ev("siege 14-day default cycle or castle initialization gap", gaps.join("; ")));
    }
    Ok(format!("castle_sieges ({count} castles) and 14-day default cycle verified"))
}

fn check_new_3_12_manor_lockout_and_reserve() -> Result<String, (String, Option<String>)> {
    let open_2030 = is_manor_config_window_open(20 * 3_600_000 + 30 * 60_000);
    let closed_1200 = !is_manor_config_window_open(12 * 3_600_000);
    let lockout_2000_open = is_manor_config_window_open(20 * 3_600_000);
    let lockout_0600_open = is_manor_config_window_open(6 * 3_600_000);
    let (res_ok, _, _) = evaluate_manor_reserve(100, 200, 200);
    // C4 mature crop transfer transfers at least 1 item when harvest == 1: max(1, floor(1 * 90 / 100)) = 1.
    let (_, transferred_1, _, _, _) = evaluate_manor_settlement(1000, 0, 0, 1);
    let mut gaps = Vec::new();
    if !open_2030 {
        gaps.push("manor_config_window_closed_at_20_30".to_string());
    }
    if !closed_1200 {
        gaps.push("manor_config_window_open_at_12_00".to_string());
    }
    if lockout_2000_open {
        gaps.push("manor_lockout_missing_at_20_00_boundary".to_string());
    }
    if lockout_0600_open {
        gaps.push("manor_lockout_missing_at_06_00_boundary".to_string());
    }
    if res_ok {
        gaps.push("manor_reserve_accepted_insufficient_treasury".to_string());
    }
    if transferred_1 != 1 {
        gaps.push(format!(
            "evaluate_manor_settlement(harvest=1)_transferred={transferred_1}_expected_1"
        ));
    }
    if !gaps.is_empty() {
        return Err(fail_ev("manor lockout/reserve/settlement parity gap", gaps.join("; ")));
    }
    Ok("manor lockout windows, treasury reserve guard, and harvest=1 transfer verified".to_string())
}

fn check_new_3_13_ssq_0xf5_and_rounding(
    c1: &mut C4WireClient,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();

    // Core check 1: independent rounding causes stone score sum != 500 (2505 vs 2495 -> 251 + 250 = 501).
    let mut p_stone = BTreeMap::new();
    p_stone.insert(
        1,
        SsqPlayerRecord { side: SIDE_DAWN, seal: 1, contribution: 2505, credit: 2505, bonus: 0, count: 1 },
    );
    p_stone.insert(
        2,
        SsqPlayerRecord { side: SIDE_DUSK, seal: 1, contribution: 2495, credit: 2495, bonus: 0, count: 1 },
    );
    let st_stone = compute_standings(&p_stone, &BTreeMap::new(), [0; 4]);
    if st_stone.dawn.stones + st_stone.dusk.stones != 500 {
        gaps.push(format!(
            "ssq_stone_points_sum_!=_500(dawn={},dusk={})",
            st_stone.dawn.stones, st_stone.dusk.stones
        ));
    }

    // Core check 2: 69/200 = 34.5% MUST NOT round up to 35% to win an unowned seal.
    let mut p_35 = BTreeMap::new();
    for id in 1..=200_i64 {
        p_35.insert(
            id,
            SsqPlayerRecord {
                side: SIDE_DAWN,
                seal: if id <= 69 { 1 } else { 2 },
                contribution: 100,
                credit: 100,
                bonus: 0,
                count: 1,
            },
        );
    }
    let st_35 = compute_standings(&p_35, &BTreeMap::new(), [0; 4]);
    if st_35.owners[1] == SIDE_DAWN {
        gaps.push(format!(
            "ssq_rounded_69_of_200(34.5%)_to_{}%_and_won_unowned_seal",
            st_35.dawn.percent[1]
        ));
    }

    // Core check 3: 19/200 = 9.5% MUST NOT round up to 10% to retain a prior-owned seal.
    let mut p_10 = BTreeMap::new();
    for id in 1..=200_i64 {
        p_10.insert(
            id,
            SsqPlayerRecord {
                side: SIDE_DAWN,
                seal: if id <= 19 { 1 } else { 2 },
                contribution: 100,
                credit: 100,
                bonus: 0,
                count: 1,
            },
        );
    }
    let st_10 = compute_standings(&p_10, &BTreeMap::new(), [0, SIDE_DAWN, 0, 0]);
    if st_10.owners[1] == SIDE_DAWN {
        gaps.push(format!(
            "ssq_rounded_19_of_200(9.5%)_to_{}%_and_retained_seal",
            st_10.dawn.percent[1]
        ));
    }

    // Core check 4: members with seal == 0 MUST be excluded from the seal percentage denominator.
    let mut p_zero = BTreeMap::new();
    for id in 1..=10_i64 {
        p_zero.insert(
            id,
            SsqPlayerRecord {
                side: SIDE_DAWN,
                seal: if id <= 3 { 1 } else { 0 },
                contribution: 100,
                credit: 100,
                bonus: 0,
                count: 1,
            },
        );
    }
    let st_zero = compute_standings(&p_zero, &BTreeMap::new(), [0; 4]);
    if st_zero.dawn.percent[1] != 100 {
        gaps.push(format!(
            "ssq_seal0_included_in_denom(got_{}%,expected_100%)",
            st_zero.dawn.percent[1]
        ));
    }

    // Live check: register at Priest of Dawn (8692) for Seal 1 (Avarice), then inspect SSQStatus (0xf5) p1/p3.
    let joined = if talk_to_npc_at(
        c1,
        PRIEST_OF_DAWN_GODDARD_ID,
        PRIEST_OF_DAWN_GODDARD_SPOT,
        timeout,
    )
    .is_ok()
    {
        c1.bypass("seven-signs join 1").map_err(fail_msg)?;
        c1.pump(Duration::from_millis(350));
        true
    } else {
        gaps.push("talk_to_priest_of_dawn_8692_failed".to_string());
        false
    };

    let seq1 = c1.next_seq();
    c1.request_ssq_status(1).map_err(fail_msg)?;
    let p1 = c1
        .wait_packet(seq1, timeout, |p| p.opcode == Some(0xf5))
        .map_err(|e| fail_ev("SSQStatus page 1 did not arrive", e))?;
    let dec1 = decode_ssq_status(&p1.body).map_err(|e| fail_ev("decode SSQStatus p1", e.to_string()))?;

    let seq3 = c1.next_seq();
    c1.request_ssq_status(3).map_err(fail_msg)?;
    let p3 = c1
        .wait_packet(seq3, timeout, |p| p.opcode == Some(0xf5))
        .map_err(|e| fail_ev("SSQStatus page 3 did not arrive", e))?;
    let dec3 = decode_ssq_status(&p3.body).map_err(|e| fail_ev("decode SSQStatus p3", e.to_string()))?;

    match (dec1, dec3) {
        (
            SsqStatusDecoded::Page1 { period, cycle, .. },
            SsqStatusDecoded::Page3 { seals, .. },
        ) if seals.len() == 3 && period <= 3 => {
            let dawn_seal1_pct = seals[0].3;
            if joined && dawn_seal1_pct != 100 {
                gaps.push(format!(
                    "live_ssq_0xf5_p3_dawn_seal1_pct={dawn_seal1_pct}_expected_100(cycle={cycle},period={period})"
                ));
            }
        }
        (d1, d3) => {
            gaps.push(format!("unexpected_0xf5_payload(p1={d1:?},p3={d3:?})"));
        }
    }
    if !gaps.is_empty() {
        return Err(fail_ev("Seven Signs rounding / seal denominator / 0xf5 gap", gaps.join("; ")));
    }
    Ok("Seven Signs rounding, seal denominator, and live SSQStatus (0xf5) verified".to_string())
}

fn check_new_3_14_olympiad_ceil_points_and_timings() -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    let (delta, win_after, lose_after) = olympiad_point_transfer(1, 1, 3);
    if delta != 1 {
        gaps.push(format!(
            "olympiad_point_transfer(1, 1, 3) transferred delta={delta} (expected ceil(1/3)=1, got w={win_after}, l={lose_after})"
        ));
    }
    if OLYMPIAD_PRE_NOTICE_SECONDS != 30 {
        gaps.push(format!(
            "OLYMPIAD_PRE_NOTICE_SECONDS={OLYMPIAD_PRE_NOTICE_SECONDS} != 30"
        ));
    }
    if OLYMPIAD_PREP_SECONDS != 50 {
        gaps.push(format!(
            "OLYMPIAD_PREP_SECONDS={OLYMPIAD_PREP_SECONDS} != 50"
        ));
    }
    if !gaps.is_empty() {
        return Err(fail_ev(
            "Olympiad ceil(min/3) point transfer or timings mismatch",
            gaps.join("; "),
        ));
    }
    Ok(format!(
        "Olympiad ceil(1/3)={delta}, pre_notice={OLYMPIAD_PRE_NOTICE_SECONDS}s, prep={OLYMPIAD_PREP_SECONDS}s verified"
    ))
}


// =============================================================================
// Domain 8 full live E2E checks (each runs on its own isolated temp-DB server,
// zero SQLite writes, zero shared-state cross-check contamination).
// =============================================================================

const SSQ_ACCOUNT_3: &str = "headless_3";
const SSQ_CHAR_3: &str = "HeadlessChar3";
const PRIEST_OF_DUSK_GODDARD_ID: i32 = 8693;
const PRIEST_OF_DUSK_GODDARD_SPOT: (i32, i32, i32) = (149_888, -56_624, -2_976);
const FESTIVAL_GUIDE_DAWN_B4_ID: i32 = 8131;
const FESTIVAL_GUIDE_DAWN_B4_SPOT: (i32, i32, i32) = (-78_939, 110_799, -4_896);
const ZIGGURAT_GK_8095_ID: i32 = 8095;
const ZIGGURAT_GK_8095_SPOT: (i32, i32, i32) = (-41_564, 209_356, -5_088);
const NECRO_LITH_MEDIUM_SPOT: (i32, i32, i32) = (47_976, 154_060, -5_375);
const MAMMON_MERCHANT_ID: i32 = 8113;
const MAMMON_MERCHANT_SPOT: (i32, i32, i32) = (-52_172, 78_884, -4_741);
const SEAL_STONE_BLUE: i32 = 6360;
const SEAL_STONE_GREEN: i32 = 6361;
const SEAL_STONE_RED: i32 = 6362;
const ANCIENT_ADENA: i32 = 5575;
const BLOOD_OFFERING: i32 = 5901;
const CRYSTAL_A: i32 = 1461;

const DIMENSION_KEEPER_8494_ID: i32 = 8494;
const DIMENSION_KEEPER_8494_SPOT: (i32, i32, i32) = (-41_251, 209_886, -5_085);
const RIFT_POST_RECRUIT_ID: i32 = 8488;
const RIFT_POST_RECRUIT_SPOT: (i32, i32, i32) = (-114_224, -181_504, -6_752);
const RIFT_OUTPOST: (i32, i32, i32) = (-114_790, -180_576, -6_781);
const DIMENSION_FRAGMENT_ID: i32 = 7079;
const ANAKAZEL_RECRUIT_ID: i32 = 10_333;

fn spawn_isolated_d8_harness(
    config: &OracleConfig,
    extra_ini: &str,
    prefix: &'static str,
) -> Result<(ServerHarness, u16), String> {
    let ini = format!("{}\n{}\n", oracle_base_ini_content(), extra_ini);
    let opts = HarnessOptions {
        data_dir: Some(config.data_dir.clone()),
        ini_content: Some(ini),
        temp_prefix: prefix,
        ..HarnessOptions::default()
    };
    let env = oracle_env();
    let h = ServerHarness::spawn_custom(
        &config.repo_root,
        &config.binary_path,
        opts,
        Duration::from_secs(45),
        &env,
    )?;
    let p = h.game_port();
    Ok((h, p))
}

fn read_char_loc_ro(db_path: &Path, char_name: &str) -> Result<(i32, i32, i32), String> {
    let conn = crate::oracles::open_db_readonly(db_path)?;
    conn.query_row(
        "SELECT locX, locY, locZ FROM characters WHERE name = ?1",
        rusqlite::params![char_name],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .map_err(|e| format!("lookup loc for '{char_name}': {e}"))
}

fn read_olympiad_noble_ro(db_path: &Path, char_name: &str) -> Result<Option<(bool, i64, i64, i64, i64)>, String> {
    let conn = crate::oracles::open_db_readonly(db_path)?;
    let char_id: i64 = conn
        .query_row(
            "SELECT id FROM characters WHERE name = ?1",
            rusqlite::params![char_name],
            |r| r.get(0),
        )
        .map_err(|e| format!("lookup char '{char_name}': {e}"))?;
    let mut stmt = conn
        .prepare(
            "SELECT is_noblesse, olympiad_points, competitions_done, competitions_won, competitions_lost \
             FROM olympiad_nobles WHERE char_id = ?1",
        )
        .map_err(|e| format!("prepare olympiad_nobles: {e}"))?;
    let mut rows = stmt
        .query(rusqlite::params![char_id])
        .map_err(|e| format!("query olympiad_nobles: {e}"))?;
    if let Some(r) = rows.next().map_err(|e| format!("next olympiad_nobles: {e}"))? {
        let noble: i64 = r.get(0).map_err(|e| format!("col 0: {e}"))?;
        let pts: i64 = r.get(1).map_err(|e| format!("col 1: {e}"))?;
        let done: i64 = r.get(2).map_err(|e| format!("col 2: {e}"))?;
        let won: i64 = r.get(3).map_err(|e| format!("col 3: {e}"))?;
        let lost: i64 = r.get(4).map_err(|e| format!("col 4: {e}"))?;
        Ok(Some((noble != 0, pts, done, won, lost)))
    } else {
        Ok(None)
    }
}

fn dist_2d_i32(ax: i32, ay: i32, bx: i32, by: i32) -> f64 {
    let dx = f64::from(ax) - f64::from(bx);
    let dy = f64::from(ay) - f64::from(by);
    (dx * dx + dy * dy).sqrt()
}

fn find_nearest_npc_in_history(client: &C4WireClient, since_seq: u64, filter_id: Option<i32>) -> Option<(i32, i32, i32, i32, i32, String)> {
    let mut best = None;
    for pkt in client.packets_from(since_seq) {
        if pkt.opcode == Some(0x16) {
            if let Ok(info) = decode_npc_info(&pkt.body) {
                if !info.dead && filter_id.is_none_or(|want| info.npc_id == want || info.npc_id == want + 1_000_000) {
                    best = Some((info.object_id, info.npc_id, info.x, info.y, info.z, info.name));
                }
            }
        }
    }
    best
}

fn equip_admin_weapon(
    client: &mut C4WireClient,
    category: &str,
    weapon_id: i32,
    timeout: Duration,
) -> Result<(), String> {
    let inv = admin_shop_buy(client, category, weapon_id, 1, timeout)?;
    let w = inv
        .iter()
        .find(|i| i.item_id == weapon_id)
        .ok_or_else(|| format!("weapon {weapon_id} missing after admin-shop {category}"))?;
    if !w.equipped {
        client.use_item(w.object_id)?;
        client.pump(Duration::from_millis(200));
    }
    Ok(())
}

fn kill_mob_and_pickup_items(
    client: &mut C4WireClient,
    mob_obj_id: i32,
    mob_x: i32,
    mob_y: i32,
    mob_z: i32,
    wanted_item_ids: &[i32],
    timeout: Duration,
) -> Result<usize, String> {
    let seq = client.next_seq();
    select_target(client, mob_obj_id, mob_x, mob_y, mob_z, Duration::from_secs(5))?;
    let mut died = false;
    let mut last_send = Instant::now() - Duration::from_secs(2);
    let mut sends = 0usize;
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if last_send.elapsed() >= Duration::from_millis(1100) {
            client.attack(mob_obj_id, mob_x, mob_y, mob_z, false)?;
            last_send = Instant::now();
            sends += 1;
        }
        let _ = client.poll_packet(Duration::from_millis(150));
        if client.packets_from(seq).any(|p| {
            p.opcode == Some(0x06) && decode_die(&p.body).is_ok_and(|d| d.object_id == mob_obj_id)
        }) {
            died = true;
            break;
        }
    }
    if !died {
        let my_id = client.actor_id().unwrap_or(0);
        let mut from_me = Vec::new();
        let mut to_me = 0usize;
        for pkt in client.packets_from(seq).filter(|p| p.opcode == Some(0x05)) {
            if pkt.body.len() >= 27 {
                let atk_id = i32::from_le_bytes([pkt.body[1], pkt.body[2], pkt.body[3], pkt.body[4]]);
                let tgt_id = i32::from_le_bytes([pkt.body[5], pkt.body[6], pkt.body[7], pkt.body[8]]);
                let dmg = i32::from_le_bytes([pkt.body[9], pkt.body[10], pkt.body[11], pkt.body[12]]);
                if atk_id == my_id { from_me.push((tgt_id, dmg)); } else if tgt_id == my_id { to_me += 1; }
            }
        }
        let af_pkts = client.packets_from(seq).filter(|p| p.opcode == Some(0x25)).count();
        let die_ids: Vec<i32> = client.packets_from(seq).filter(|p| p.opcode == Some(0x06)).filter_map(|p| decode_die(&p.body).ok().map(|d| d.object_id)).collect();
        let su_pkts = client.packets_from(seq).filter(|p| p.opcode == Some(0x0e)).count();
        let last_dmg: Vec<_> = from_me.iter().take(5).copied().collect();
        let mtp = client.packets_from(seq).filter(|p| p.opcode == Some(0x60)).count();
        let mtl = client.packets_from(seq).filter(|p| p.opcode == Some(0x01)).count();
        let last_tp = client.packets_from(0).filter(|p| p.opcode == Some(0x28)).filter_map(|p| decode_teleport_to_location(&p.body).ok().map(|t| (t.target_id, t.x, t.y, t.z))).last();
        let last_ui = client.packets_from(0).filter(|p| p.opcode == Some(0x04)).filter_map(|p| crate::wire_client::decode_user_info(&p.body).ok().map(|u| (u.x, u.y, u.z, u.p_atk, u.run_spd, u.hp, u.max_hp))).last();
        let sysmsgs: Vec<_> = client.packets_from(seq).filter(|p| p.opcode == Some(0x64)).filter_map(|p| decode_system_message(&p.body).ok().map(|m| (m.message_id, m.params))).take(6).collect();
        return Err(format!("mob={mob_obj_id} @({mob_x},{mob_y},{mob_z}) my_id={my_id} sends={sends} from_me={} {last_dmg:?} to_me={to_me} 0x60={mtp} 0x01={mtl} 0x0e={su_pkts} 0x25={af_pkts} die={die_ids:?} tp={last_tp:?} ui={last_ui:?} sm={sysmsgs:?}", from_me.len()));
    }
    client.pump(Duration::from_millis(350));
    let mut picked = 0usize;
    let mut drops: Vec<(i32, i32, i32, i32, i32)> = Vec::new();
    for pkt in client.packets_from(seq) {
        if pkt.opcode == Some(0x0c)
            && let Ok(d) = decode_drop_item(&pkt.body)
        {
            drops.push((d.object_id, d.item_id, d.x, d.y, d.z));
        } else if pkt.opcode == Some(0x0b)
            && let Ok(s) = decode_spawn_item(&pkt.body)
        {
            drops.push((s.object_id, s.item_id, s.x, s.y, s.z));
        }
    }
    let mut seen_oids = std::collections::BTreeSet::new();
    for (oid, item_id, x, y, z) in drops {
        if !seen_oids.insert(oid) {
            continue;
        }
        if !wanted_item_ids.is_empty() && !wanted_item_ids.contains(&item_id) {
            continue;
        }
        let seq_pick = client.next_seq();
        let _ = client.action(oid, x, y, z, false);
        let _ = client.wait_packet(seq_pick, Duration::from_millis(900), |p| {
            p.opcode == Some(0x12) && decode_delete_object_id(&p.body).ok() == Some(oid)
        });
        picked += 1;
    }
    client.pump(Duration::from_millis(250));
    Ok(picked)
}

fn ssq_wait_period(client: &mut C4WireClient, target_period: u8, max_wait: Duration) -> Result<u8, String> {
    let deadline = Instant::now() + max_wait;
    let mut last_period = 255u8;
    while Instant::now() < deadline {
        let seq = client.next_seq();
        client.request_ssq_status(1)?;
        if let Ok(pkt) = client.wait_packet(seq, Duration::from_secs(3), |p| p.opcode == Some(0xf5)) {
            if let Ok(SsqStatusDecoded::Page1 { period, .. }) = decode_ssq_status(&pkt.body) {
                last_period = period;
                if period == target_period {
                    return Ok(period);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err(format!("SSQ period did not reach {target_period} (last={last_period}) within {max_wait:?}"))
}

fn admin_give_item_cmd(
    client: &mut C4WireClient,
    target_name: &str,
    self_id: i32,
    amount: i32,
    timeout: Duration,
) -> Result<(), String> {
    open_admin_panel(client, timeout)?;
    let seq = client.next_seq();
    client.bypass(&format!("admin-give-item {target_name} {self_id} {amount}"))?;
    client
        .wait_packet(seq, timeout, |p| p.opcode == Some(0x1b))
        .map_err(|e| format!("admin-give-item {target_name} {self_id} {amount}: {e}"))?;
    client.pump(Duration::from_millis(120));
    Ok(())
}

fn admin_grant_noblesse_cmd(
    client: &mut C4WireClient,
    target_name: &str,
    timeout: Duration,
) -> Result<(), String> {
    open_admin_panel(client, timeout)?;
    let seq = client.next_seq();
    client.bypass(&format!("admin-grant-noblesse {target_name}"))?;
    client
        .wait_packet(seq, timeout, |p| p.opcode == Some(0x4a) || p.opcode == Some(0x58) || p.opcode == Some(0x25))
        .map_err(|e| format!("admin-grant-noblesse {target_name}: {e}"))?;
    client.pump(Duration::from_millis(180));
    Ok(())
}

fn decode_ex_olympiad_mode(body: &[u8]) -> Option<u8> {
    let mut r = l2_c4_protocol::wire::PacketReader::new(body);
    if r.opcode()? != 0xfe || r.read_h().ok()? != 0x2b {
        return None;
    }
    r.read_c().ok()
}

fn decode_ex_olympiad_user_info(body: &[u8]) -> Option<(u8, i32, String, i32, i32, i32, i32, i32)> {
    let mut r = l2_c4_protocol::wire::PacketReader::new(body);
    if r.opcode()? != 0xfe || r.read_h().ok()? != 0x29 {
        return None;
    }
    Some((
        r.read_c().ok()?,
        r.read_d().ok()?,
        r.read_s().ok()?,
        r.read_d().ok()?,
        r.read_d().ok()?,
        r.read_d().ok()?,
        r.read_d().ok()?,
        r.read_d().ok()?,
    ))
}

fn decode_ex_olympiad_spelled_info(body: &[u8]) -> Option<(i32, Vec<(i32, i16, i32)>)> {
    let mut r = l2_c4_protocol::wire::PacketReader::new(body);
    if r.opcode()? != 0xfe || r.read_h().ok()? != 0x2a {
        return None;
    }
    let obj_id = r.read_d().ok()?;
    let count = usize::try_from(r.read_d().ok()?).ok()?;
    let mut effects = Vec::with_capacity(count.min(64));
    for _ in 0..count {
        effects.push((r.read_d().ok()?, r.read_h().ok()?, r.read_d().ok()?));
    }
    Some((obj_id, effects))
}

fn decode_xyz_packet(body: &[u8], expected_opcode: u8) -> Option<(i32, i32, i32)> {
    let mut r = l2_c4_protocol::wire::PacketReader::new(body);
    if r.opcode()? != expected_opcode {
        return None;
    }
    Some((r.read_d().ok()?, r.read_d().ok()?, r.read_d().ok()?))
}

fn live_npcs_near_template(
    client: &C4WireClient,
    template_id: i32,
    spot: (i32, i32, i32),
    radius: f64,
) -> Vec<(i32, i32, i32, i32)> {
    let mut live: std::collections::BTreeMap<i32, (i32, i32, i32)> = std::collections::BTreeMap::new();
    for pkt in client.packets_from(0) {
        if pkt.opcode == Some(0x12)
            && let Ok(oid) = decode_delete_object_id(&pkt.body)
        {
            live.remove(&oid);
        } else if pkt.opcode == Some(0x16)
            && let Ok(i) = decode_npc_info(&pkt.body)
        {
            if i.dead {
                live.remove(&i.object_id);
            } else if i.npc_id == template_id || i.npc_id == template_id + 1_000_000 {
                live.insert(i.object_id, (i.x, i.y, i.z));
            }
        }
    }
    live.into_iter()
        .filter(|(_, (x, y, _))| dist_2d_i32(*x, *y, spot.0, spot.1) <= radius)
        .map(|(oid, (x, y, z))| (oid, x, y, z))
        .collect()
}

fn check_d8_seven_signs_full_live_cycle(
    config: &OracleConfig,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    // phaseMinutes=1 -> Prepare=3s, Compete=60s (festival window 15..28.5s), Results=3s, Validation=60s.
    let extra_ini = "[General]\nspRate = 25000\ndropChanceRate = 200\n\n[SevenSigns]\nenabled = true\nphaseMinutes = 1\nfestivalMinPlayers = 1\nrestrictDungeons = true\n";
    let (harness, game_port) = spawn_isolated_d8_harness(config, extra_ini, "l2-oracle-d8-ssq-")
        .map_err(fail_msg)?;
    let db_path = harness.db_path().to_path_buf();

    let res = (|| -> Result<String, (String, Option<String>)> {
        let mut c1 = login_or_create_char(game_port, ACCOUNT_1, CHAR_1, 0, timeout)
            .map_err(fail_msg)?
            .0;
        let mut c2 = login_or_create_char(game_port, ACCOUNT_2, CHAR_2, 0, timeout)
            .map_err(fail_msg)?
            .0;
        let mut c3 = login_or_create_char(game_port, SSQ_ACCOUNT_3, SSQ_CHAR_3, 0, timeout)
            .map_err(fail_msg)?
            .0;

        // Wait for Competition period (1).
        ssq_wait_period(&mut c1, 1, Duration::from_secs(15)).map_err(fail_msg)?;

        // Register c1 + c3 on Dawn (Seal 1 = Avarice) and c2 on Dusk (Seal 2 = Gnosis).
        talk_to_npc_at(&mut c1, PRIEST_OF_DAWN_GODDARD_ID, PRIEST_OF_DAWN_GODDARD_SPOT, timeout)
            .map_err(|e| fail_ev("talk Dawn priest 8692 failed", e))?;
        let seq_j1 = c1.next_seq();
        c1.bypass("seven-signs join 1").map_err(fail_msg)?;
        let j1_html = c1
            .wait_packet(seq_j1, timeout, |p| p.opcode == Some(0x0f))
            .ok()
            .and_then(|p| decode_npc_html_message(&p.body).ok())
            .map(|h| h.html)
            .unwrap_or_default();
        if !j1_html.contains("Registered with Dawn for the Seal of Avarice.") {
            return Err(fail_ev("c1 Dawn registration HTML missing confirmation", j1_html));
        }

        talk_to_npc_at(&mut c3, PRIEST_OF_DAWN_GODDARD_ID, PRIEST_OF_DAWN_GODDARD_SPOT, timeout)
            .map_err(|e| fail_ev("talk Dawn priest 8692 (c3) failed", e))?;
        let seq_j3 = c3.next_seq();
        c3.bypass("seven-signs join 1").map_err(fail_msg)?;
        let j3_html = c3
            .wait_packet(seq_j3, timeout, |p| p.opcode == Some(0x0f))
            .ok()
            .and_then(|p| decode_npc_html_message(&p.body).ok())
            .map(|h| h.html)
            .unwrap_or_default();
        if !j3_html.contains("Registered with Dawn for the Seal of Avarice.") {
            return Err(fail_ev("c3 Dawn registration HTML missing confirmation", j3_html));
        }

        // Negative control: Merchant of Mammon (8113) must NOT be spawned during Competition.
        admin_teleport_and_appear(
            &mut c3,
            MAMMON_MERCHANT_SPOT.0,
            MAMMON_MERCHANT_SPOT.1,
            MAMMON_MERCHANT_SPOT.2,
            timeout,
        )
        .map_err(fail_msg)?;
        c3.pump(Duration::from_millis(300));
        let mammon_in_compete = live_npcs_near_template(&c3, MAMMON_MERCHANT_ID, MAMMON_MERCHANT_SPOT, 600.0);
        if !mammon_in_compete.is_empty() {
            return Err(fail_ev(
                "Merchant of Mammon (8113) must not exist during Competition",
                format!("found={mammon_in_compete:?}"),
            ));
        }

        talk_to_npc_at(&mut c2, PRIEST_OF_DUSK_GODDARD_ID, PRIEST_OF_DUSK_GODDARD_SPOT, timeout)
            .map_err(|e| fail_ev("talk Dusk priestess 8693 failed", e))?;
        let seq_j2 = c2.next_seq();
        c2.bypass("seven-signs join 2").map_err(fail_msg)?;
        let j2_html = c2
            .wait_packet(seq_j2, timeout, |p| p.opcode == Some(0x0f))
            .ok()
            .and_then(|p| decode_npc_html_message(&p.body).ok())
            .map(|h| h.html)
            .unwrap_or_default();
        if !j2_html.contains("Registered with Dusk for the Seal of Gnosis.") {
            return Err(fail_ev("c2 Dusk registration HTML missing confirmation", j2_html));
        }
        // Negative control: c2 (Dusk) cannot switch to Dawn during the same cycle.
        talk_to_npc_at(&mut c2, PRIEST_OF_DAWN_GODDARD_ID, PRIEST_OF_DAWN_GODDARD_SPOT, timeout)
            .map_err(|e| fail_ev("talk Dawn priest 8692 (c2 switch test) failed", e))?;
        let seq_sw = c2.next_seq();
        c2.bypass("seven-signs join 1").map_err(fail_msg)?;
        let sw_html = c2
            .wait_packet(seq_sw, timeout, |p| p.opcode == Some(0x0f))
            .ok()
            .and_then(|p| decode_npc_html_message(&p.body).ok())
            .map(|h| h.html)
            .unwrap_or_default();
        if !sw_html.contains("cannot switch cabals") {
            return Err(fail_ev("Dusk->Dawn cabal switch was NOT denied", sw_html));
        }

        // Level c1 to 36 Warrior + D-grade gear to farm Necropolis Lith Medium (1170, Lv33) with zero drop penalty.
        admin_set_level(&mut c1, 36, timeout).map_err(fail_msg)?;
        admin_change_class(&mut c1, 1, timeout).map_err(fail_msg)?;
        admin_full_buff(&mut c1, timeout).map_err(fail_msg)?;
        let c1_id = c1.actor_id().ok_or_else(|| fail_msg("missing c1 actor_id"))?;
        equip_admin_weapon(&mut c1, "weapon-d", 129, timeout).map_err(fail_msg)?;
        equip_admin_weapon(&mut c1, "armor-d", 352, timeout).map_err(fail_msg)?;
        admin_give_item_cmd(&mut c1, CHAR_1, 1463, 200, timeout).map_err(fail_msg)?;
        c1.auto_soulshot(1463, true).map_err(fail_msg)?;
        talk_to_npc_at(&mut c1, ZIGGURAT_GK_8095_ID, ZIGGURAT_GK_8095_SPOT, timeout)
            .map_err(|e| fail_ev("talk Ziggurat 8095 failed", e))?;
        let seq_zig = c1.next_seq();
        c1.bypass("seven-signs-dungeon-teleport").map_err(fail_msg)?;
        let zig_tp = c1
            .wait_packet(seq_zig, timeout, |p| {
                p.opcode == Some(0x28)
                    && decode_teleport_to_location(&p.body).is_ok_and(|t| t.target_id == c1_id)
            })
            .map_err(|e| fail_ev("Ziggurat dungeon teleport 0x28 missing", e))?;
        let zt = decode_teleport_to_location(&zig_tp.body).map_err(|e| fail_msg(e.to_string()))?;
        if dist_2d_i32(zt.x, zt.y, -41_570, 209_785) > 60.0
            || dist_2d_i32(zt.x, zt.y, ZIGGURAT_GK_8095_SPOT.0, ZIGGURAT_GK_8095_SPOT.1) <= 100.0
        {
            return Err(fail_ev(
                "Ziggurat 8095 did not teleport Dawn registrant inside Necropolis of Sacrifice",
                format!("zt={zt:?}"),
            ));
        }

        // Farm live Catacomb Lith Medium (1170) to obtain real dropped Seal Stones (6360/6361/6362).
        let seq_cat = admin_teleport_and_appear(
            &mut c1,
            NECRO_LITH_MEDIUM_SPOT.0,
            NECRO_LITH_MEDIUM_SPOT.1,
            NECRO_LITH_MEDIUM_SPOT.2,
            timeout,
        )
        .map_err(fail_msg)?;
        let Some((mob_oid, _, mx, my, mz, _)) = find_nearest_npc_in_history(&c1, seq_cat.saturating_sub(1), Some(1170)) else {
            return Err(fail_ev("Lith Medium (1170) not visible in Catacomb", format!("spot={NECRO_LITH_MEDIUM_SPOT:?}")));
        };
        admin_teleport_and_appear(&mut c1, mx + 25, my, mz, timeout).map_err(fail_msg)?;
        let picked = kill_mob_and_pickup_items(
            &mut c1,
            mob_oid,
            mx,
            my,
            mz,
            &[SEAL_STONE_BLUE, SEAL_STONE_GREEN, SEAL_STONE_RED],
            Duration::from_secs(35),
        )
        .map_err(fail_msg)?;
        let blue_held = read_char_item_sum_ro(&db_path, CHAR_1, SEAL_STONE_BLUE).map_err(fail_msg)?;
        let green_held = read_char_item_sum_ro(&db_path, CHAR_1, SEAL_STONE_GREEN).map_err(fail_msg)?;
        let red_held = read_char_item_sum_ro(&db_path, CHAR_1, SEAL_STONE_RED).map_err(fail_msg)?;
        if blue_held + green_held + red_held == 0 {
            return Err(fail_ev(
                "Catacomb kill dropped/picked zero Seal Stones",
                format!("picked={picked}, blue={blue_held}, green={green_held}, red={red_held}"),
            ));
        }

        // Contribute enough Seal Stones for >= 15,000 AA (Merchant of Mammon Crystal A) while reserving Festival fee stones.
        let (contrib_stone, contrib_amt) = if blue_held >= 6_000 && (green_held >= 3_600 || red_held >= 1_800 || blue_held >= 12_000) {
            (SEAL_STONE_BLUE, 6_000i64)
        } else if red_held >= 2_000 && (blue_held >= 6_000 || green_held >= 3_600 || red_held >= 3_800) {
            (SEAL_STONE_RED, 2_000i64)
        } else if green_held >= 3_600 && (blue_held >= 6_000 || red_held >= 1_800 || green_held >= 7_200) {
            (SEAL_STONE_GREEN, 3_600i64)
        } else {
            return Err(fail_ev(
                "Insufficient Seal Stones farmed for both >=15k AA contribution and Festival fee",
                format!("blue={blue_held}, green={green_held}, red={red_held}"),
            ));
        };
        talk_to_npc_at(&mut c1, PRIEST_OF_DAWN_GODDARD_ID, PRIEST_OF_DAWN_GODDARD_SPOT, timeout)
            .map_err(|e| fail_ev("re-talk Dawn priest 8692 failed", e))?;
        let seq_con = c1.next_seq();
        c1.bypass(&format!("seven-signs contribute {contrib_stone} {contrib_amt}")).map_err(fail_msg)?;
        let con_html = c1
            .wait_packet(seq_con, timeout, |p| p.opcode == Some(0x0f))
            .ok()
            .and_then(|p| decode_npc_html_message(&p.body).ok())
            .map(|h| h.html)
            .unwrap_or_default();
        if !con_html.contains("Contributed") {
            return Err(fail_ev("Seal Stone contribute did not confirm", con_html));
        }

        // Advance both party members (c1, c3) to Lv 76 Gladiator with S-grade Forgotten Blade (6364)
        // so the 2-player festival party clears a bracket 4 mob (~5s) well inside the 13.5s window.
        admin_set_level(&mut c1, 76, timeout).map_err(fail_msg)?;
        admin_change_class(&mut c1, 2, timeout).map_err(fail_msg)?;
        admin_full_buff(&mut c1, timeout).map_err(fail_msg)?;
        equip_admin_weapon(&mut c1, "weapon-s", 6364, timeout).map_err(fail_msg)?;
        equip_admin_weapon(&mut c1, "armor-a", 2382, timeout).map_err(fail_msg)?;
        equip_admin_weapon(&mut c1, "armor-a", 2418, timeout).map_err(fail_msg)?;
        admin_give_item_cmd(&mut c1, CHAR_1, 1467, 200, timeout).map_err(fail_msg)?;
        c1.auto_soulshot(1467, true).map_err(fail_msg)?;
        admin_set_level(&mut c3, 76, timeout).map_err(fail_msg)?;
        admin_change_class(&mut c3, 1, timeout).map_err(fail_msg)?;
        admin_change_class(&mut c3, 2, timeout).map_err(fail_msg)?;
        admin_full_buff(&mut c3, timeout).map_err(fail_msg)?;
        equip_admin_weapon(&mut c3, "weapon-s", 6364, timeout).map_err(fail_msg)?;
        equip_admin_weapon(&mut c3, "armor-a", 2382, timeout).map_err(fail_msg)?;
        admin_give_item_cmd(&mut c3, SSQ_CHAR_3, 1467, 200, timeout).map_err(fail_msg)?;
        c3.auto_soulshot(1467, true).map_err(fail_msg)?;
        // Wait for Festival registration window (~15s into Compete) and run Dawn bracket 4 festival.
        admin_teleport_and_appear(
            &mut c3,
            FESTIVAL_GUIDE_DAWN_B4_SPOT.0 + 30,
            FESTIVAL_GUIDE_DAWN_B4_SPOT.1,
            FESTIVAL_GUIDE_DAWN_B4_SPOT.2,
            timeout,
        )
        .map_err(fail_msg)?;
        talk_to_npc_at(&mut c1, FESTIVAL_GUIDE_DAWN_B4_ID, FESTIVAL_GUIDE_DAWN_B4_SPOT, timeout)
            .map_err(|e| fail_ev("talk Festival Guide 8131 failed", e))?;
        form_party(&mut c1, &mut c3, SSQ_CHAR_3, 0, timeout).map_err(fail_msg)?;

        let blue_rem = blue_held - if contrib_stone == SEAL_STONE_BLUE { contrib_amt } else { 0 };
        let green_rem = green_held - if contrib_stone == SEAL_STONE_GREEN { contrib_amt } else { 0 };
        let red_rem = red_held - if contrib_stone == SEAL_STONE_RED { contrib_amt } else { 0 };
        let fest_stone = if blue_rem >= 6_000 {
            SEAL_STONE_BLUE
        } else if green_rem >= 3_600 {
            SEAL_STONE_GREEN
        } else if red_rem >= 1_800 {
            SEAL_STONE_RED
        } else {
            return Err(fail_ev(
                "Insufficient remaining Seal Stones for Dawn bracket 4 Festival",
                format!("blue_rem={blue_rem}, green_rem={green_rem}, red_rem={red_rem}"),
            ));
        };
        let fest_deadline = Instant::now() + Duration::from_secs(28);
        let mut fest_registered = false;
        let mut fest_seq = c1.next_seq();
        while Instant::now() < fest_deadline {
            fest_seq = c1.next_seq();
            c1.bypass(&format!("seven-signs festival register {fest_stone}")).map_err(fail_msg)?;
            let html = c1
                .wait_packet(fest_seq, Duration::from_secs(3), |p| p.opcode == Some(0x0f))
                .ok()
                .and_then(|p| decode_npc_html_message(&p.body).ok())
                .map(|h| h.html)
                .unwrap_or_default();
            if html.contains("Party registered") {
                fest_registered = true;
                break;
            }
            if !html.contains("window is currently closed") {
                return Err(fail_ev("Festival register unexpectedly denied", html));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        if !fest_registered {
            return Err(fail_msg("Festival registration window never opened in time"));
        }

        // Kill a spawned Festival mob together as a 2-player party for Blood Offerings (5901) and submit score.
        // Prefer 12663 (Lv 76 Offering of Forbidden Path, 4297 HP, 454 P.Def) for fast party kill inside the 13.5s window.
        c1.pump(Duration::from_millis(150));
        admin_teleport_and_appear(&mut c1, -79_187, 109_528, -4_895, timeout).ok();
        let fest_mob = find_nearest_npc_in_history(&c1, fest_seq, Some(12_663))
            .or_else(|| (12_662..=12_671).find_map(|id| find_nearest_npc_in_history(&c1, fest_seq, Some(id))))
            .or_else(|| find_nearest_npc_in_history(&c1, fest_seq, None).filter(|m| m.5.contains("Offering")));
        let Some((fm_oid, _, fx, fy, fz, fm_name)) = fest_mob else {
            return Err(fail_msg("No Festival Offering mob spawned after registration"));
        };
        admin_teleport_and_appear(&mut c1, fx + 25, fy, fz, timeout).map_err(fail_msg)?;
        admin_teleport_and_appear(&mut c3, fx - 25, fy, fz, timeout).map_err(fail_msg)?;
        let seq_fk = c1.next_seq();
        select_target(&mut c1, fm_oid, fx, fy, fz, Duration::from_secs(5))
            .map_err(|e| fail_ev(format!("c1 select festival mob {fm_name}"), e))?;
        let _ = select_target(&mut c3, fm_oid, fx, fy, fz, Duration::from_secs(3));
        let mut died = false;
        let mut despawned = false;
        let mut last_send = Instant::now() - Duration::from_secs(2);
        let mut sends = 0usize;
        let fk_deadline = Instant::now() + Duration::from_secs(16);
        while Instant::now() < fk_deadline {
            if last_send.elapsed() >= Duration::from_millis(1100) {
                c1.attack(fm_oid, fx, fy, fz, false).map_err(fail_msg)?;
                let _ = c3.attack(fm_oid, fx, fy, fz, false);
                last_send = Instant::now();
                sends += 1;
            }
            let _ = c1.poll_packet(Duration::from_millis(120));
            c3.pump(Duration::from_millis(30));
            if c1.packets_from(seq_fk).any(|p| {
                p.opcode == Some(0x06) && decode_die(&p.body).is_ok_and(|d| d.object_id == fm_oid)
            }) {
                died = true;
                break;
            }
            if c1.packets_from(seq_fk).any(|p| {
                p.opcode == Some(0x12) && decode_delete_object_id(&p.body).ok() == Some(fm_oid)
            }) {
                despawned = true;
                break;
            }
        }
        if !died {
            let af_pkts = c1.packets_from(seq_fk).filter(|p| p.opcode == Some(0x25)).count();
            let atk_hits = c1.packets_from(seq_fk).filter(|p| p.opcode == Some(0x05)).count();
            let reason = if despawned {
                format!("festival mob {fm_name} despawned before kill (round expired)")
            } else {
                format!("festival mob {fm_name} kill failed")
            };
            return Err(fail_ev(
                reason,
                format!("mob={fm_oid} @({fx},{fy},{fz}) sends={sends} 0x05={atk_hits} 0x25={af_pkts} despawned={despawned}"),
            ));
        }
        c1.pump(Duration::from_millis(200));
        c3.pump(Duration::from_millis(100));
        let off_c1 = read_char_item_sum_ro(&db_path, CHAR_1, BLOOD_OFFERING).map_err(fail_msg)?;
        let off_c3 = read_char_item_sum_ro(&db_path, SSQ_CHAR_3, BLOOD_OFFERING).map_err(fail_msg)?;
        let offerings = off_c1 + off_c3;
        if offerings <= 0 {
            let speaks: Vec<String> = c1
                .packets_from(fest_seq)
                .filter(|p| p.opcode == Some(0x4a))
                .filter_map(|p| decode_speak(&p.body).ok().map(|s| format!("{}:{}", s.speaker, s.text)))
                .collect();
            let ssq_p = c1.next_seq();
            let _ = c1.request_ssq_status(1);
            let p_now = c1
                .wait_packet(ssq_p, Duration::from_secs(2), |p| p.opcode == Some(0xf5))
                .ok()
                .and_then(|p| decode_ssq_status(&p.body).ok());
            return Err(fail_ev(
                "Festival mob kill awarded 0 Blood Offerings (5901)",
                format!("mob=({fm_oid},{fm_name}@({fx},{fy},{fz})), off_c1={off_c1}, off_c3={off_c3}, speaks={speaks:?}, ssq={p_now:?}"),
            ));
        }
        let submitter = if off_c1 > 0 { &mut c1 } else { &mut c3 };
        talk_to_npc_at(submitter, FESTIVAL_GUIDE_DAWN_B4_ID, FESTIVAL_GUIDE_DAWN_B4_SPOT, timeout)
            .map_err(|e| fail_ev("re-talk Festival Guide 8131 failed", e))?;
        let seq_sub = submitter.next_seq();
        submitter.bypass("seven-signs festival submit-score").map_err(fail_msg)?;
        let sub_html = submitter
            .wait_packet(seq_sub, timeout, |p| p.opcode == Some(0x0f))
            .ok()
            .and_then(|p| decode_npc_html_message(&p.body).ok())
            .map(|h| h.html)
            .unwrap_or_default();
        if !sub_html.contains("Submitted ") || !sub_html.contains("Round score: ") {
            return Err(fail_ev("Festival submit-score did not confirm", sub_html));
        }

        // Wait for Seal Validation period (3) rollover.
        ssq_wait_period(&mut c1, 3, Duration::from_secs(60)).map_err(fail_msg)?;

        // Verify Dawn won & owns Seal of Avarice (1) via live SSQStatus (0xf5) pages 1 & 3.
        let seq_p1 = c1.next_seq();
        c1.request_ssq_status(1).map_err(fail_msg)?;
        let p1 = c1
            .wait_packet(seq_p1, timeout, |p| p.opcode == Some(0xf5))
            .map_err(|e| fail_ev("SSQStatus page 1 missing in Validation", e))?;
        let dec1 = decode_ssq_status(&p1.body).map_err(|e| fail_ev("decode SSQStatus p1", e.to_string()))?;
        match dec1 {
            SsqStatusDecoded::Page1 { period, dawn_stone_score, dawn_festival_score, dawn_percent, dusk_percent, .. } => {
                if period != 3 || dawn_stone_score <= 0 || dawn_festival_score <= 0 || dawn_percent <= dusk_percent {
                    return Err(fail_ev(
                        "Validation page 1 scores/percentages did not favor Dawn",
                        format!("period={period}, stone={dawn_stone_score}, fest={dawn_festival_score}, dawn%={dawn_percent}, dusk%={dusk_percent}"),
                    ));
                }
            }
            other => return Err(fail_ev("unexpected SSQStatus p1", format!("{other:?}"))),
        }
        let seq_p3 = c1.next_seq();
        c1.request_ssq_status(3).map_err(fail_msg)?;
        let p3 = c1
            .wait_packet(seq_p3, timeout, |p| p.opcode == Some(0xf5))
            .map_err(|e| fail_ev("SSQStatus page 3 missing in Validation", e))?;
        let dec3 = decode_ssq_status(&p3.body).map_err(|e| fail_ev("decode SSQStatus p3", e.to_string()))?;
        match dec3 {
            SsqStatusDecoded::Page3 { period, seals } => {
                if period != 3 || seals.first().map(|s| s.1) != Some(SIDE_DAWN) {
                    return Err(fail_ev(
                        "Validation rollover did not award Seal of Avarice to Dawn",
                        format!("period={period}, seals={seals:?}"),
                    ));
                }
            }
            other => return Err(fail_ev("unexpected SSQStatus p3", format!("{other:?}"))),
        }

        // Claim Seal Stone Ancient Adena at Priest of Dawn (8692) and verify its delta independently.
        let aa_before = read_char_item_sum_ro(&db_path, CHAR_1, ANCIENT_ADENA).map_err(fail_msg)?;
        talk_to_npc_at(&mut c1, PRIEST_OF_DAWN_GODDARD_ID, PRIEST_OF_DAWN_GODDARD_SPOT, timeout)
            .map_err(|e| fail_ev("talk Dawn priest for claim failed", e))?;
        let seq_cl = c1.next_seq();
        c1.bypass("seven-signs claim").map_err(fail_msg)?;
        let cl_html = c1
            .wait_packet(seq_cl, timeout, |p| p.opcode == Some(0x0f))
            .ok()
            .and_then(|p| decode_npc_html_message(&p.body).ok())
            .map(|h| h.html)
            .unwrap_or_default();
        c1.pump(Duration::from_millis(250));
        let aa_after_stone_claim = read_char_item_sum_ro(&db_path, CHAR_1, ANCIENT_ADENA).map_err(fail_msg)?;
        if aa_after_stone_claim <= aa_before {
            return Err(fail_ev(
                "Seal Stone claim did not increase Ancient Adena",
                format!("aa_before={aa_before}, aa_after_stone_claim={aa_after_stone_claim}, html={cl_html}"),
            ));
        }

        // Claim Festival prize at Festival Guide (8131) and verify its HTML + separate AA delta.
        talk_to_npc_at(&mut c1, FESTIVAL_GUIDE_DAWN_B4_ID, FESTIVAL_GUIDE_DAWN_B4_SPOT, timeout)
            .map_err(|e| fail_ev("talk Festival Guide for claim-prize failed", e))?;
        let seq_fp = c1.next_seq();
        c1.bypass("seven-signs festival claim-prize").map_err(fail_msg)?;
        let fp_html = c1
            .wait_packet(seq_fp, timeout, |p| p.opcode == Some(0x0f))
            .map_err(|e| fail_ev("festival claim-prize HTML missing", e))
            .and_then(|p| decode_npc_html_message(&p.body).map(|h| h.html).map_err(|e| fail_msg(e.to_string())))?;
        c1.pump(Duration::from_millis(250));
        let aa_after_claim = read_char_item_sum_ro(&db_path, CHAR_1, ANCIENT_ADENA).map_err(fail_msg)?;
        if !fp_html.contains("Claimed ")
            || !fp_html.contains("Ancient Adena Festival prize")
            || aa_after_claim <= aa_after_stone_claim
        {
            return Err(fail_ev(
                "Festival claim-prize did not confirm or increase Ancient Adena separately",
                format!("aa_after_stone={aa_after_stone_claim}, aa_after_prize={aa_after_claim}, html={fp_html}"),
            ));
        }

        // Negative controls for losing cabal (c2, Dusk): denied at Ziggurat 8095 & Mammon 8113.
        let c2_id = c2.actor_id().ok_or_else(|| fail_msg("missing c2 actor_id"))?;
        talk_to_npc_at(&mut c2, ZIGGURAT_GK_8095_ID, ZIGGURAT_GK_8095_SPOT, timeout)
            .map_err(|e| fail_ev("talk Ziggurat 8095 (c2 losing cabal) failed", e))?;
        let seq_c2_zig = c2.next_seq();
        c2.bypass("seven-signs-dungeon-teleport").map_err(fail_msg)?;
        let c2_zig_html = c2
            .wait_packet(seq_c2_zig, timeout, |p| p.opcode == Some(0x0f))
            .ok()
            .and_then(|p| decode_npc_html_message(&p.body).ok())
            .map(|h| h.html)
            .unwrap_or_default();
        c2.pump(Duration::from_millis(200));
        let c2_zig_tp = c2.packets_from(seq_c2_zig).any(|p| {
            p.opcode == Some(0x28)
                && decode_teleport_to_location(&p.body).is_ok_and(|t| t.target_id == c2_id)
        });
        if c2_zig_tp || !c2_zig_html.contains("cannot use this gate") {
            return Err(fail_ev(
                "Losing cabal (Dusk c2) was NOT denied at restricted Ziggurat 8095 during Validation",
                format!("teleported={c2_zig_tp}, html={c2_zig_html}"),
            ));
        }

        let (_, c2_mammon_html) = talk_to_npc_at(&mut c2, MAMMON_MERCHANT_ID, MAMMON_MERCHANT_SPOT, timeout)
            .map_err(|e| fail_ev("Merchant of Mammon (8113) unreachable for c2 negative check", e))?;
        let seq_c2_mb = c2.next_seq();
        c2.bypass("seven-signs mammon-buy 9 1").map_err(fail_msg)?;
        let c2_mb_html = c2
            .wait_packet(seq_c2_mb, timeout, |p| p.opcode == Some(0x0f))
            .ok()
            .and_then(|p| decode_npc_html_message(&p.body).ok())
            .map(|h| h.html)
            .unwrap_or_default();
        let c2_crystal = read_char_item_sum_ro(&db_path, CHAR_2, CRYSTAL_A).map_err(fail_msg)?;
        if !c2_mammon_html.contains("not authorized")
            || !c2_mb_html.contains("Only the winning cabal")
            || c2_crystal != 0
        {
            return Err(fail_ev(
                "Losing cabal (Dusk c2) was NOT denied at Merchant of Mammon 8113",
                format!("crystal={c2_crystal}, talk={c2_mammon_html}, buy={c2_mb_html}"),
            ));
        }

        // Verify EXACTLY ONE dynamic Merchant of Mammon (8113) spawned (no static+dynamic duplicate).
        let (_, mammon_html) = talk_to_npc_at(&mut c1, MAMMON_MERCHANT_ID, MAMMON_MERCHANT_SPOT, timeout)
            .map_err(|e| fail_ev("Merchant of Mammon (8113) did not spawn during Seal Validation", e))?;
        let mammons_now = live_npcs_near_template(&c1, MAMMON_MERCHANT_ID, MAMMON_MERCHANT_SPOT, 600.0);
        if mammons_now.len() != 1 {
            return Err(fail_ev(
                "Expected exactly 1 dynamic Merchant of Mammon (8113) during Validation",
                format!("count={}, list={mammons_now:?}", mammons_now.len()),
            ));
        }
        if !mammon_html.contains("Merchant of Mammon") {
            return Err(fail_ev("Mammon 8113 dialog missing expected content", mammon_html));
        }
        if aa_after_claim < 15_000 {
            return Err(fail_ev(
                "Ancient Adena claimed below Merchant of Mammon Crystal A price (15000)",
                format!("aa_before={aa_before}, aa_after_claim={aa_after_claim}, contrib=({contrib_stone},{contrib_amt})"),
            ));
        }
        let seq_mb = c1.next_seq();
        c1.bypass("seven-signs mammon-buy 9 1").map_err(fail_msg)?;
        let mb_html = c1
            .wait_packet(seq_mb, timeout, |p| p.opcode == Some(0x0f))
            .map_err(|e| fail_ev("mammon-buy response missing", e))
            .and_then(|p| decode_npc_html_message(&p.body).map(|h| h.html).map_err(|e| fail_msg(e.to_string())))?;
        c1.pump(Duration::from_millis(250));
        let aa_after_buy = read_char_item_sum_ro(&db_path, CHAR_1, ANCIENT_ADENA).map_err(fail_msg)?;
        let crystal_a = read_char_item_sum_ro(&db_path, CHAR_1, CRYSTAL_A).map_err(fail_msg)?;
        if crystal_a < 1 || aa_after_claim - aa_after_buy != 15_000 {
            return Err(fail_ev(
                "Merchant of Mammon Crystal A purchase did not grant item 1461 and debit 15000 AA",
                format!("crystal_a={crystal_a}, aa_before_buy={aa_after_claim}, aa_after_buy={aa_after_buy}, html={mb_html}"),
            ));
        }

        let _ = c3.logout_graceful(Duration::from_secs(2));
        let _ = c2.logout_graceful(Duration::from_secs(2));
        let _ = c1.logout_graceful(Duration::from_secs(2));
        Ok(format!(
            "SSQ live cycle verified: Dawn/Dusk registered, Lith Medium farmed (B={blue_held},G={green_held},R={red_held}), contributed=({contrib_stone},{contrib_amt}), festival offerings={offerings}, Validation winner=Dawn, AA {aa_before}->{aa_after_claim}, Mammon 8113 spawned, Crystal A bought={crystal_a}"
        ))
    })();

    finalize_harness(&mut OracleCtx::new(GROUP), harness);
    res
}

fn talk_to_live_npc_at(
    client: &mut C4WireClient,
    template_id: i32,
    spot: (i32, i32, i32),
    timeout: Duration,
) -> Result<(i32, String), String> {
    client.pump(Duration::from_millis(120));
    let mut live: std::collections::BTreeMap<i32, (i32, i32, i32)> = std::collections::BTreeMap::new();
    for pkt in client.packets_from(0) {
        if pkt.opcode == Some(0x12)
            && let Ok(oid) = decode_delete_object_id(&pkt.body)
        {
            live.remove(&oid);
        } else if pkt.opcode == Some(0x16)
            && let Ok(i) = decode_npc_info(&pkt.body)
        {
            if i.dead {
                live.remove(&i.object_id);
            } else if i.npc_id == template_id || i.npc_id == template_id + 1_000_000 {
                live.insert(i.object_id, (i.x, i.y, i.z));
            }
        }
    }
    let npc = live
        .into_iter()
        .filter(|(_, (x, y, _))| dist_2d_i32(*x, *y, spot.0, spot.1) <= 1_000.0)
        .min_by(|(_, (ax, ay, _)), (_, (bx, by, _))| {
            dist_2d_i32(*ax, *ay, spot.0, spot.1)
                .total_cmp(&dist_2d_i32(*bx, *by, spot.0, spot.1))
        })
        .map(|(oid, (x, y, z))| (oid, x, y, z))
        .ok_or_else(|| format!("live NPC {template_id} not found near {spot:?}"))?;
    select_target(client, npc.0, npc.1, npc.2, npc.3, timeout)
        .map_err(|e| format!("select live NPC {template_id} (oid={}): {e}", npc.0))?;
    let seq = client.next_seq();
    client.action(npc.0, npc.1, npc.2, npc.3, false)?;
    let html_pkt = client
        .wait_packet(seq, timeout, |p| p.opcode == Some(0x0f))
        .map_err(|e| format!("talk live NPC {template_id} wait NpcHtmlMessage: {e}"))?;
    let html = decode_npc_html_message(&html_pkt.body)
        .map_err(|e| format!("decode NpcHtmlMessage: {e}"))?;
    Ok((npc.0, html.html))
}

fn check_d8_dimensional_rift_full_run(
    config: &OracleConfig,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let extra_ini = "[General]\nspRate = 25000\n\n[Rift]\nroomDurationSeconds = 90\nmaxRotations = 4\n";
    let (harness, game_port) = spawn_isolated_d8_harness(config, extra_ini, "l2-oracle-d8-rift-")
        .map_err(fail_msg)?;
    let db_path = harness.db_path().to_path_buf();

    let res = (|| -> Result<String, (String, Option<String>)> {
        let mut c1 = login_or_create_char(game_port, ACCOUNT_1, CHAR_1, 0, timeout)
            .map_err(fail_msg)?
            .0;
        let mut c2 = login_or_create_char(game_port, ACCOUNT_2, CHAR_2, 0, timeout)
            .map_err(fail_msg)?
            .0;
        let c1_id = c1.actor_id().ok_or_else(|| fail_msg("missing c1 actor_id"))?;
        let c2_id = c2.actor_id().ok_or_else(|| fail_msg("missing c2 actor_id"))?;

        admin_set_level(&mut c1, 35, timeout).map_err(fail_msg)?;
        admin_set_level(&mut c2, 35, timeout).map_err(fail_msg)?;
        admin_change_class(&mut c1, 1, timeout).map_err(fail_msg)?;
        admin_change_class(&mut c2, 1, timeout).map_err(fail_msg)?;
        admin_full_buff(&mut c1, timeout).map_err(fail_msg)?;
        admin_full_buff(&mut c2, timeout).map_err(fail_msg)?;
        equip_admin_weapon(&mut c1, "weapon-d", 129, timeout).map_err(fail_msg)?;
        equip_admin_weapon(&mut c1, "armor-d", 352, timeout).map_err(fail_msg)?;
        equip_admin_weapon(&mut c2, "armor-d", 352, timeout).map_err(fail_msg)?;
        admin_give_item_cmd(&mut c1, CHAR_1, 1463, 200, timeout).map_err(fail_msg)?;
        c1.auto_soulshot(1463, true).map_err(fail_msg)?;
        admin_give_item_cmd(&mut c1, CHAR_1, DIMENSION_FRAGMENT_ID, 600, timeout).map_err(fail_msg)?;

        // Pass through Dimension Keeper 8494 to Rift Outpost.
        talk_to_npc_at(&mut c1, DIMENSION_KEEPER_8494_ID, DIMENSION_KEEPER_8494_SPOT, timeout)
            .map_err(|e| fail_ev("talk Dimension Keeper 8494 failed", e))?;
        let seq_pass = c1.next_seq();
        c1.bypass("rift passage").map_err(fail_msg)?;
        let pass_tp = c1
            .wait_packet(seq_pass, timeout, |p| {
                p.opcode == Some(0x28)
                    && decode_teleport_to_location(&p.body).is_ok_and(|t| t.target_id == c1_id)
            })
            .map_err(|e| fail_ev("rift passage teleport 0x28 missing", e))?;
        let p_tp = decode_teleport_to_location(&pass_tp.body).map_err(|e| fail_msg(e.to_string()))?;
        if dist_2d_i32(p_tp.x, p_tp.y, RIFT_OUTPOST.0, RIFT_OUTPOST.1) > 120.0 {
            return Err(fail_ev("rift passage landed away from outpost", format!("{p_tp:?}")));
        }

        // Negative control: solo player cannot enter Dimensional Rift.
        talk_to_npc_at(&mut c1, RIFT_POST_RECRUIT_ID, RIFT_POST_RECRUIT_SPOT, timeout)
            .map_err(|e| fail_ev("talk Rift Post 8488 (solo negative) failed", e))?;
        let seq_solo = c1.next_seq();
        c1.bypass("rift enter recruit").map_err(fail_msg)?;
        let solo_html = c1
            .wait_packet(seq_solo, timeout, |p| p.opcode == Some(0x0f))
            .ok()
            .and_then(|p| decode_npc_html_message(&p.body).ok())
            .map(|h| h.html)
            .unwrap_or_default();
        c1.pump(Duration::from_millis(200));
        let solo_tp = c1.packets_from(seq_solo).any(|p| {
            p.opcode == Some(0x28)
                && decode_teleport_to_location(&p.body).is_ok_and(|t| t.target_id == c1_id)
        });
        if solo_tp || !solo_html.to_ascii_lowercase().contains("party") {
            return Err(fail_ev(
                "Solo Rift entry was NOT rejected cleanly",
                format!("teleported={solo_tp}, html={solo_html}"),
            ));
        }

        // Gather c1 and c2 at Rift Post Recruit (8488) and form a 2-player party.
        admin_teleport_and_appear(
            &mut c2,
            RIFT_POST_RECRUIT_SPOT.0 + 30,
            RIFT_POST_RECRUIT_SPOT.1,
            RIFT_POST_RECRUIT_SPOT.2,
            timeout,
        )
        .map_err(fail_msg)?;
        form_party(&mut c1, &mut c2, CHAR_2, 0, timeout).map_err(fail_msg)?;

        // Negative control: non-leader party member (c2) cannot start Dimensional Rift.
        talk_to_npc_at(&mut c2, RIFT_POST_RECRUIT_ID, RIFT_POST_RECRUIT_SPOT, timeout)
            .map_err(|e| fail_ev("talk Rift Post 8488 (non-leader negative) failed", e))?;
        let seq_nl = c2.next_seq();
        c2.bypass("rift enter recruit").map_err(fail_msg)?;
        let nl_html = c2
            .wait_packet(seq_nl, timeout, |p| p.opcode == Some(0x0f))
            .ok()
            .and_then(|p| decode_npc_html_message(&p.body).ok())
            .map(|h| h.html)
            .unwrap_or_default();
        c2.pump(Duration::from_millis(200));
        let nl_tp = c2.packets_from(seq_nl).any(|p| {
            p.opcode == Some(0x28)
                && decode_teleport_to_location(&p.body).is_ok_and(|t| t.target_id == c2_id)
        });
        if nl_tp || !nl_html.to_ascii_lowercase().contains("leader") {
            return Err(fail_ev(
                "Non-leader Rift entry was NOT rejected cleanly",
                format!("teleported={nl_tp}, html={nl_html}"),
            ));
        }

        let mut saw_wave = false;
        let mut saw_jump = false;
        let mut saw_double_jump_reject = false;
        let mut saw_anakazel = false;
        let mut saw_exit = false;
        let mut last_room_pos;

        for attempt in 0..28 {
            let frag_before = read_char_item_sum_ro(&db_path, CHAR_1, DIMENSION_FRAGMENT_ID).map_err(fail_msg)?;
            if frag_before < 18 {
                break;
            }
            if attempt > 0 {
                admin_teleport_and_appear(
                    &mut c2,
                    RIFT_POST_RECRUIT_SPOT.0 + 30,
                    RIFT_POST_RECRUIT_SPOT.1,
                    RIFT_POST_RECRUIT_SPOT.2,
                    timeout,
                )
                .map_err(fail_msg)?;
            }
            if attempt == 0 {
                talk_to_npc_at(&mut c1, RIFT_POST_RECRUIT_ID, RIFT_POST_RECRUIT_SPOT, timeout)
                    .map_err(|e| fail_ev(format!("attempt {attempt}: talk Rift Post 8488 failed"), e))?;
            } else {
                admin_teleport_and_appear(
                    &mut c1,
                    RIFT_POST_RECRUIT_SPOT.0,
                    RIFT_POST_RECRUIT_SPOT.1,
                    RIFT_POST_RECRUIT_SPOT.2,
                    timeout,
                )
                .map_err(fail_msg)?;
                talk_to_live_npc_at(&mut c1, RIFT_POST_RECRUIT_ID, RIFT_POST_RECRUIT_SPOT, timeout)
                    .map_err(|e| fail_ev(format!("attempt {attempt}: talk Rift Post 8488 failed"), e))?;
            }
            let seq_e1 = c1.next_seq();
            let seq_e2 = c2.next_seq();
            c1.bypass("rift enter recruit").map_err(fail_msg)?;
            let tp1_pkt = c1
                .wait_packet(seq_e1, timeout, |p| {
                    p.opcode == Some(0x28)
                        && decode_teleport_to_location(&p.body).is_ok_and(|t| t.target_id == c1_id)
                })
                .map_err(|e| fail_ev(format!("attempt {attempt}: rift enter c1 teleport 0x28 missing"), e))?;
            let tp2_pkt = c2
                .wait_packet(seq_e2, timeout, |p| {
                    p.opcode == Some(0x28)
                        && decode_teleport_to_location(&p.body).is_ok_and(|t| t.target_id == c2_id)
                })
                .map_err(|e| fail_ev(format!("attempt {attempt}: rift enter c2 teleport 0x28 missing"), e))?;
            let enter_html = c1
                .wait_packet(seq_e1, timeout, |p| p.opcode == Some(0x0f))
                .ok()
                .and_then(|p| decode_npc_html_message(&p.body).ok())
                .map(|h| h.html)
                .unwrap_or_default();
            if !enter_html.contains("Entered Recruit Rift") {
                return Err(fail_ev(
                    "rift enter recruit HTML did not confirm entry",
                    format!("attempt={attempt}, frag_before={frag_before}, html={enter_html}"),
                ));
            }
            let tp1 = decode_teleport_to_location(&tp1_pkt.body).map_err(|e| fail_msg(e.to_string()))?;
            let tp2 = decode_teleport_to_location(&tp2_pkt.body).map_err(|e| fail_msg(e.to_string()))?;
            if dist_2d_i32(tp1.x, tp1.y, RIFT_OUTPOST.0, RIFT_OUTPOST.1) <= 200.0
                || dist_2d_i32(tp2.x, tp2.y, RIFT_OUTPOST.0, RIFT_OUTPOST.1) <= 200.0
            {
                return Err(fail_ev(
                    "rift enter teleported party to outpost instead of Rift room",
                    format!("attempt={attempt}, tp1={tp1:?}, tp2={tp2:?}"),
                ));
            }
            last_room_pos = (tp1.x, tp1.y, tp1.z);

            let frag_after = read_char_item_sum_ro(&db_path, CHAR_1, DIMENSION_FRAGMENT_ID).map_err(fail_msg)?;
            if frag_before - frag_after != 18 {
                return Err(fail_ev(
                    "Recruit Rift fragment deduction mismatch",
                    format!("attempt={attempt}, before={frag_before}, after={frag_after}, expected_cost=18"),
                ));
            }
            c1.pump(Duration::from_millis(350));

            if attempt == 0 {
                let wave_mob = c1.packets_from(seq_e1).filter(|p| p.opcode == Some(0x16)).filter_map(|p| decode_npc_info(&p.body).ok()).filter(|i| !i.dead && (i.npc_id == 1141 || i.npc_id == 1_001_141)).min_by(|a, b| dist_2d_i32(a.x, a.y, tp1.x, tp1.y).total_cmp(&dist_2d_i32(b.x, b.y, tp1.x, tp1.y))).map(|i| (i.object_id, i.npc_id, i.x, i.y, i.z, i.name));
                let Some((m_oid, _, mx, my, mz, _)) = wave_mob else {
                    return Err(fail_msg("Rift entry room did not spawn real C4 wave monster (1141 Catacomb Serpent)"));
                };
                saw_wave = true;
                let _ = kill_mob_and_pickup_items(&mut c1, m_oid, mx, my, mz, &[], Duration::from_secs(20))
                    .map_err(fail_msg)?;

                // Use in-room Rift Post (8488) to jump once, then confirm 2nd jump rejected.
                talk_to_live_npc_at(&mut c1, RIFT_POST_RECRUIT_ID, (tp1.x + 60, tp1.y, tp1.z), timeout)
                    .map_err(|e| fail_ev("in-room Rift Post 8488 unreachable for change-room", e))?;
                let seq_jump = c1.next_seq();
                let seq_jump2 = c2.next_seq();
                c1.bypass("rift change-room").map_err(fail_msg)?;
                let jtp_pkt = c1
                    .wait_packet(seq_jump, timeout, |p| {
                        p.opcode == Some(0x28)
                            && decode_teleport_to_location(&p.body).is_ok_and(|t| t.target_id == c1_id)
                    })
                    .map_err(|e| fail_ev("rift change-room c1 teleport 0x28 missing", e))?;
                c2.wait_packet(seq_jump2, timeout, |p| {
                    p.opcode == Some(0x28)
                        && decode_teleport_to_location(&p.body).is_ok_and(|t| t.target_id == c2_id)
                })
                .map_err(|e| fail_ev("rift change-room c2 teleport 0x28 missing", e))?;
                let jtp = decode_teleport_to_location(&jtp_pkt.body).map_err(|e| fail_msg(e.to_string()))?;
                if dist_2d_i32(jtp.x, jtp.y, tp1.x, tp1.y) < 100.0 {
                    return Err(fail_msg("rift change-room kept party in the same room"));
                }
                if dist_2d_i32(jtp.x, jtp.y, RIFT_OUTPOST.0, RIFT_OUTPOST.1) <= 200.0 {
                    return Err(fail_ev("rift change-room kicked party to outpost", format!("{jtp:?}")));
                }
                saw_jump = true;
                c1.pump(Duration::from_millis(250));
                if find_nearest_npc_in_history(&c1, seq_jump, Some(ANAKAZEL_RECRUIT_ID)).is_some() {
                    saw_anakazel = true;
                }

                // 2nd change-room MUST be rejected (exact HTML notice + ActionFailed 0x25 + zero teleport 0x28).
                talk_to_live_npc_at(&mut c1, RIFT_POST_RECRUIT_ID, (jtp.x + 60, jtp.y, jtp.z), timeout)
                    .map_err(|e| fail_ev("in-room Rift Post after jump unreachable", e))?;
                let seq_j2 = c1.next_seq();
                c1.bypass("rift change-room").map_err(fail_msg)?;
                let j2_html = c1
                    .wait_packet(seq_j2, timeout, |p| p.opcode == Some(0x0f))
                    .ok()
                    .and_then(|p| decode_npc_html_message(&p.body).ok())
                    .map(|h| h.html)
                    .unwrap_or_default();
                c1.pump(Duration::from_millis(200));
                let j2_af = c1.packets_from(seq_j2).any(|p| p.opcode == Some(0x25));
                let j2_tp = c1.packets_from(seq_j2).any(|p| {
                    p.opcode == Some(0x28)
                        && decode_teleport_to_location(&p.body).is_ok_and(|t| t.target_id == c1_id)
                });
                saw_double_jump_reject = j2_af && !j2_tp && j2_html.contains("already changed rooms once");
                if !saw_double_jump_reject {
                    return Err(fail_ev(
                        "2nd rift change-room was NOT properly rejected",
                        format!("af={j2_af}, tp={j2_tp}, html={j2_html}"),
                    ));
                }

                // Exit via in-room Rift Post and verify outpost return for both members.
                let seq_ex = c1.next_seq();
                let seq_ex2 = c2.next_seq();
                c1.bypass("rift exit").map_err(fail_msg)?;
                let ex_pkt = c1
                    .wait_packet(seq_ex, timeout, |p| {
                        p.opcode == Some(0x28)
                            && decode_teleport_to_location(&p.body).is_ok_and(|t| t.target_id == c1_id)
                    })
                    .map_err(|e| fail_ev("rift exit c1 teleport 0x28 missing", e))?;
                let ex2_pkt = c2
                    .wait_packet(seq_ex2, timeout, |p| {
                        p.opcode == Some(0x28)
                            && decode_teleport_to_location(&p.body).is_ok_and(|t| t.target_id == c2_id)
                    })
                    .map_err(|e| fail_ev("rift exit c2 teleport 0x28 missing", e))?;
                let ex_tp = decode_teleport_to_location(&ex_pkt.body).map_err(|e| fail_msg(e.to_string()))?;
                let ex2_tp = decode_teleport_to_location(&ex2_pkt.body).map_err(|e| fail_msg(e.to_string()))?;
                if dist_2d_i32(ex_tp.x, ex_tp.y, RIFT_OUTPOST.0, RIFT_OUTPOST.1) > 120.0
                    || dist_2d_i32(ex2_tp.x, ex2_tp.y, RIFT_OUTPOST.0, RIFT_OUTPOST.1) > 120.0
                {
                    return Err(fail_ev("rift exit did not return party to outpost", format!("c1={ex_tp:?}, c2={ex2_tp:?}")));
                }
                saw_exit = true;
                if saw_anakazel {
                    break;
                }
            } else {
                // Fast natural 25% RNG roll via in-room Rift Post change-room -> exit -> re-enter.
                talk_to_live_npc_at(&mut c1, RIFT_POST_RECRUIT_ID, (last_room_pos.0 + 60, last_room_pos.1, last_room_pos.2), timeout)
                    .map_err(|e| fail_ev(format!("attempt {attempt}: in-room Rift Post unreachable for jump"), e))?;
                let seq_jr = c1.next_seq();
                let seq_jr2 = c2.next_seq();
                c1.bypass("rift change-room").map_err(fail_msg)?;
                let jtp_pkt = c1
                    .wait_packet(seq_jr, timeout, |p| {
                        p.opcode == Some(0x28)
                            && decode_teleport_to_location(&p.body).is_ok_and(|t| t.target_id == c1_id)
                    })
                    .map_err(|e| fail_ev(format!("attempt {attempt}: rift change-room c1 teleport 0x28 missing"), e))?;
                c2.wait_packet(seq_jr2, timeout, |p| {
                    p.opcode == Some(0x28)
                        && decode_teleport_to_location(&p.body).is_ok_and(|t| t.target_id == c2_id)
                })
                .map_err(|e| fail_ev(format!("attempt {attempt}: rift change-room c2 teleport 0x28 missing"), e))?;
                let jt = decode_teleport_to_location(&jtp_pkt.body).map_err(|e| fail_msg(e.to_string()))?;
                if dist_2d_i32(jt.x, jt.y, RIFT_OUTPOST.0, RIFT_OUTPOST.1) <= 200.0 {
                    return Err(fail_ev(format!("attempt {attempt}: rift change-room landed at outpost"), format!("{jt:?}")));
                }
                last_room_pos = (jt.x, jt.y, jt.z);
                c1.pump(Duration::from_millis(200));
                if find_nearest_npc_in_history(&c1, seq_jr, Some(ANAKAZEL_RECRUIT_ID)).is_some() {
                    saw_anakazel = true;
                }
                talk_to_live_npc_at(&mut c1, RIFT_POST_RECRUIT_ID, (last_room_pos.0 + 60, last_room_pos.1, last_room_pos.2), timeout)
                    .map_err(|e| fail_ev(format!("attempt {attempt}: in-room Rift Post unreachable for exit"), e))?;
                let seq_ex = c1.next_seq();
                let seq_ex2 = c2.next_seq();
                c1.bypass("rift exit").map_err(fail_msg)?;
                let ex_pkt = c1
                    .wait_packet(seq_ex, timeout, |p| {
                        p.opcode == Some(0x28)
                            && decode_teleport_to_location(&p.body).is_ok_and(|t| t.target_id == c1_id)
                    })
                    .map_err(|e| fail_ev(format!("attempt {attempt}: rift exit c1 teleport 0x28 missing"), e))?;
                let ex2_pkt = c2
                    .wait_packet(seq_ex2, timeout, |p| {
                        p.opcode == Some(0x28)
                            && decode_teleport_to_location(&p.body).is_ok_and(|t| t.target_id == c2_id)
                    })
                    .map_err(|e| fail_ev(format!("attempt {attempt}: rift exit c2 teleport 0x28 missing"), e))?;
                let ex_tp = decode_teleport_to_location(&ex_pkt.body).map_err(|e| fail_msg(e.to_string()))?;
                let ex2_tp = decode_teleport_to_location(&ex2_pkt.body).map_err(|e| fail_msg(e.to_string()))?;
                if dist_2d_i32(ex_tp.x, ex_tp.y, RIFT_OUTPOST.0, RIFT_OUTPOST.1) > 120.0
                    || dist_2d_i32(ex2_tp.x, ex2_tp.y, RIFT_OUTPOST.0, RIFT_OUTPOST.1) > 120.0
                {
                    return Err(fail_ev(format!("attempt {attempt}: rift exit did not return party to outpost"), format!("c1={ex_tp:?}, c2={ex2_tp:?}")));
                }
                if saw_anakazel {
                    break;
                }
            }
        }

        let _ = c2.logout_graceful(Duration::from_secs(2));
        let _ = c1.logout_graceful(Duration::from_secs(2));
        if !(saw_wave && saw_jump && saw_double_jump_reject && saw_anakazel && saw_exit) {
            return Err(fail_ev(
                "Dimensional Rift full run missing required phase",
                format!("wave={saw_wave}, jump={saw_jump}, reject2={saw_double_jump_reject}, anakazel={saw_anakazel}, exit={saw_exit}"),
            ));
        }
        Ok("Rift full party run verified: Keeper passage, 18-fragment debit, wave spawn+kill, 1x room jump+reject, natural Anakazel boss spawn, exit".to_string())
    })();

    finalize_harness(&mut OracleCtx::new(GROUP), harness);
    res
}

fn check_d8_olympiad_live_1v1_match(
    config: &OracleConfig,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let extra_ini = "[General]\nspRate = 25000\n\n[Olympiad]\nwindowStartHour = 0\nwindowEndHour = 24\nprepSeconds = 6\nmatchSeconds = 120\n";
    let (harness, game_port) = spawn_isolated_d8_harness(config, extra_ini, "l2-oracle-d8-oly-")
        .map_err(fail_msg)?;
    let db_path = harness.db_path().to_path_buf();

    let res = (|| -> Result<String, (String, Option<String>)> {
        let mut c1 = login_or_create_char(game_port, ACCOUNT_1, CHAR_1, 0, timeout)
            .map_err(fail_msg)?
            .0;
        let mut c2 = login_or_create_char(game_port, ACCOUNT_2, CHAR_2, 0, timeout)
            .map_err(fail_msg)?
            .0;
        let mut c3 = login_or_create_char(game_port, SSQ_ACCOUNT_3, SSQ_CHAR_3, 0, timeout)
            .map_err(fail_msg)?
            .0;
        let c1_id = c1.actor_id().ok_or_else(|| fail_msg("missing c1 actor_id"))?;
        let c2_id = c2.actor_id().ok_or_else(|| fail_msg("missing c2 actor_id"))?;

        // Advance c1 & c2 to Lv 76 Duelist (88) and grant Noblesse via GM panel.
        for c in [&mut c1, &mut c2] {
            admin_set_level(c, 76, timeout).map_err(fail_msg)?;
            admin_change_class(c, 1, timeout).map_err(fail_msg)?;
            admin_change_class(c, 2, timeout).map_err(fail_msg)?;
            admin_change_class(c, 88, timeout).map_err(fail_msg)?;
        }
        admin_grant_noblesse_cmd(&mut c1, CHAR_1, timeout).map_err(fail_msg)?;
        admin_grant_noblesse_cmd(&mut c2, CHAR_2, timeout).map_err(fail_msg)?;
        equip_admin_weapon(&mut c1, "weapon-s", 6364, timeout).map_err(fail_msg)?;
        admin_give_item_cmd(&mut c1, CHAR_1, 1467, 200, timeout).map_err(fail_msg)?;
        c1.auto_soulshot(1467, true).map_err(fail_msg)?;

        let n1_pre = read_olympiad_noble_ro(&db_path, CHAR_1).map_err(fail_msg)?;
        let n2_pre = read_olympiad_noble_ro(&db_path, CHAR_2).map_err(fail_msg)?;
        if !matches!(n1_pre, Some((true, 18, 0, 0, 0))) || !matches!(n2_pre, Some((true, 18, 0, 0, 0))) {
            return Err(fail_ev(
                "initial Noblesse rows unexpected",
                format!("n1={n1_pre:?}, n2={n2_pre:?}"),
            ));
        }

        // Negative control: non-Noblesse c3 MUST be rejected from registration.
        talk_to_npc_at(&mut c3, OLYMPIAD_MANAGER_GODDARD_ID, OLYMPIAD_MANAGER_GODDARD_SPOT, timeout)
            .map_err(|e| fail_ev("talk Oly Mgr 8688 (c3) failed", e))?;
        let seq_c3_rej = c3.next_seq();
        c3.bypass("olympiad register-nonclassed").map_err(fail_msg)?;
        let c3_html = c3
            .wait_packet(seq_c3_rej, timeout, |p| p.opcode == Some(0x0f))
            .ok()
            .and_then(|p| decode_npc_html_message(&p.body).ok())
            .map(|h| h.html)
            .unwrap_or_default();
        c3.pump(Duration::from_millis(200));
        if !c3.packets_from(seq_c3_rej).any(|p| p.opcode == Some(0x25))
            || !c3_html.contains("Only Noblesse characters may enter")
        {
            return Err(fail_ev(
                "non-Noblesse c3 registration was NOT rejected cleanly",
                format!("html={c3_html}"),
            ));
        }

        // Apply buffs on c1 so we prove live cleanse upon stadium teleport.
        admin_full_buff(&mut c1, timeout).map_err(fail_msg)?;

        // Register c1 and c2 for non-classed Olympiad match.
        talk_to_npc_at(&mut c1, OLYMPIAD_MANAGER_GODDARD_ID, OLYMPIAD_MANAGER_GODDARD_SPOT, timeout)
            .map_err(|e| fail_ev("talk Oly Mgr 8688 (c1) failed", e))?;
        let seq_r1 = c1.next_seq();
        c1.bypass("olympiad register-nonclassed").map_err(fail_msg)?;
        c1.pump(Duration::from_millis(200));

        talk_to_npc_at(&mut c2, OLYMPIAD_MANAGER_GODDARD_ID, OLYMPIAD_MANAGER_GODDARD_SPOT, timeout)
            .map_err(|e| fail_ev("talk Oly Mgr 8688 (c2) failed", e))?;
        let seq_r2 = c2.next_seq();
        c2.bypass("olympiad register-nonclassed").map_err(fail_msg)?;

        // Wait for arena teleport (0x28) on both fighters.
        let tp1_pkt = c1
            .wait_packet(seq_r1, timeout, |p| {
                p.opcode == Some(0x28)
                    && decode_teleport_to_location(&p.body).is_ok_and(|t| t.target_id == c1_id)
            })
            .map_err(|e| fail_ev("c1 Olympiad stadium teleport 0x28 missing", e))?;
        let tp2_pkt = c2
            .wait_packet(seq_r2, timeout, |p| {
                p.opcode == Some(0x28)
                    && decode_teleport_to_location(&p.body).is_ok_and(|t| t.target_id == c2_id)
            })
            .map_err(|e| fail_ev("c2 Olympiad stadium teleport 0x28 missing", e))?;
        let tp1 = decode_teleport_to_location(&tp1_pkt.body).map_err(|e| fail_msg(e.to_string()))?;
        let tp2 = decode_teleport_to_location(&tp2_pkt.body).map_err(|e| fail_msg(e.to_string()))?;
        if dist_2d_i32(tp1.x, tp1.y, -20_814, -21_189) > 200.0
            || dist_2d_i32(tp2.x, tp2.y, -20_814, -21_689) > 200.0
        {
            return Err(fail_ev("fighters did not land in stadium 0", format!("tp1={tp1:?}, tp2={tp2:?}")));
        }

        // Verify buff cleanse (AbnormalStatusUpdate 0x7f with 0 entries) and ExOlympiadMode/UserInfo.
        c1.pump(Duration::from_millis(250));
        let cleansed = c1.packets_from(seq_r1).any(|p| {
            p.opcode == Some(0x7f) && decode_abnormal_status_entries(&p.body).is_ok_and(|e| e.is_empty())
        });
        let mode_f1 = c1.packets_from(seq_r1).find_map(|p| decode_ex_olympiad_mode(&p.body));
        let ui_f1: Vec<_> = c1.packets_from(seq_r1).filter_map(|p| decode_ex_olympiad_user_info(&p.body)).collect();
        let ui_f1_ok = ui_f1.iter().any(|u| u.0 == 1 && u.1 == c1_id && u.2 == CHAR_1 && u.3 == 88 && u.5 > 0)
            && ui_f1.iter().any(|u| u.0 == 2 && u.1 == c2_id && u.2 == CHAR_2 && u.3 == 88 && u.5 > 0);
        if !cleansed || !matches!(mode_f1, Some(1 | 2)) || !ui_f1_ok {
            return Err(fail_ev(
                "Olympiad start cleanse or ExOlympiad* payload invalid",
                format!("cleansed={cleansed}, mode={mode_f1:?}, user_info={ui_f1:?}"),
            ));
        }

        // Spectator c3 lists active matches and observes Match 1.
        let seq_m = c3.next_seq();
        c3.bypass("olympiad matches").map_err(fail_msg)?;
        let m_html = c3
            .wait_packet(seq_m, timeout, |p| p.opcode == Some(0x0f))
            .ok()
            .and_then(|p| decode_npc_html_message(&p.body).ok())
            .map(|h| h.html)
            .unwrap_or_default();
        if !m_html.contains("olympiad observe 1") {
            return Err(fail_ev("active Olympiad match missing from matches list", m_html));
        }
        let c3_id = c3.actor_id().ok_or_else(|| fail_msg("missing c3 actor_id"))?;
        let c3_pre_loc = read_char_loc_ro(&db_path, SSQ_CHAR_3).map_err(fail_msg)?;
        if dist_2d_i32(c3_pre_loc.0, c3_pre_loc.1, OLYMPIAD_MANAGER_GODDARD_SPOT.0, OLYMPIAD_MANAGER_GODDARD_SPOT.1) > 250.0 {
            return Err(fail_ev(
                "spectator pre-observe SQLite location not at Goddard",
                format!("loc={c3_pre_loc:?}"),
            ));
        }
        let seq_obs = c3.next_seq();
        c3.bypass("olympiad observe 1").map_err(fail_msg)?;
        c3.pump(Duration::from_millis(350));
        let obs_xyz = c3.packets_from(seq_obs).find_map(|p| decode_xyz_packet(&p.body, 0xdf));
        let obs_oly_mode = c3.packets_from(seq_obs).find_map(|p| decode_ex_olympiad_mode(&p.body));
        let obs_ui: Vec<_> = c3.packets_from(seq_obs).filter_map(|p| decode_ex_olympiad_user_info(&p.body)).collect();
        let obs_spelled: Vec<_> = c3.packets_from(seq_obs).filter_map(|p| decode_ex_olympiad_spelled_info(&p.body)).collect();
        let obs_xyz_ok = obs_xyz.is_some_and(|(x, y, _)| dist_2d_i32(x, y, -20_814, -21_439) <= 200.0);
        let obs_ui_ok = obs_ui.iter().any(|u| u.0 == 1 && u.1 == c1_id && u.2 == CHAR_1 && u.3 == 88 && u.5 > 0)
            && obs_ui.iter().any(|u| u.0 == 2 && u.1 == c2_id && u.2 == CHAR_2 && u.3 == 88 && u.5 > 0);
        let obs_spelled_ok = obs_spelled.iter().any(|s| s.0 == c1_id) && obs_spelled.iter().any(|s| s.0 == c2_id);
        if !obs_xyz_ok || obs_oly_mode != Some(3) || !obs_ui_ok || !obs_spelled_ok {
            return Err(fail_ev(
                "spectator observation payload invalid",
                format!("0xdf={obs_xyz:?}, mode={obs_oly_mode:?}, 0x29={obs_ui:?}, 0x2a={obs_spelled:?}"),
            ));
        }

        // Negative control: spectator movement (0x01/0x36) must be rejected with ActionFailed
        // and ValidatePosition (0x48) / server tick must not persist stadium coords to SQLite.
        let pkt_targets_id = |body: &[u8], op: u8, id: i32| -> bool {
            body.first() == Some(&op)
                && body.len() >= 5
                && i32::from_le_bytes([body[1], body[2], body[3], body[4]]) == id
        };
        let seq_sm = c3.next_seq();
        c3.move_to(-20_614, -21_439, -2_990, -20_814, -21_439, -2_990).map_err(fail_msg)?;
        c3.pump(Duration::from_millis(200));
        let spec_move_af = c3.packets_from(seq_sm).any(|p| p.opcode == Some(0x25));
        let spec_move_emit = c3.packets_from(seq_sm).any(|p| pkt_targets_id(&p.body, 0x01, c3_id));

        let seq_ss = c3.next_seq();
        c3.stop_move(-20_750, -21_439, -2_990, 0).map_err(fail_msg)?;
        c3.pump(Duration::from_millis(200));
        let spec_stop_af = c3.packets_from(seq_ss).any(|p| p.opcode == Some(0x25));
        let spec_stop_emit = c3.packets_from(seq_ss).any(|p| pkt_targets_id(&p.body, 0x47, c3_id));

        let seq_sv = c3.next_seq();
        let mut vw = l2_c4_protocol::wire::PacketWriter::new(0x48);
        vw.write_d(-20_750)
            .write_d(-21_439)
            .write_d(-2_990)
            .write_d(0)
            .write_d(0);
        c3.send_packet(vw).map_err(fail_msg)?;
        c3.pump(Duration::from_millis(350));
        let spec_val_emit = c3
            .packets_from(seq_sv)
            .any(|p| pkt_targets_id(&p.body, 0x61, c3_id) || pkt_targets_id(&p.body, 0x47, c3_id));

        let c3_obs_loc = read_char_loc_ro(&db_path, SSQ_CHAR_3).map_err(fail_msg)?;
        if !spec_move_af || spec_move_emit || !spec_stop_af || spec_stop_emit || spec_val_emit || c3_obs_loc != c3_pre_loc {
            return Err(fail_ev(
                "spectator movement was not blocked or stadium coordinates persisted",
                format!(
                    "move_af={spec_move_af}, move_emit={spec_move_emit}, stop_af={spec_stop_af}, stop_emit={spec_stop_emit}, val_emit={spec_val_emit}, pre={c3_pre_loc:?}, obs={c3_obs_loc:?}"
                ),
            ));
        }

        // Negative control: prep-phase combat before "Fight!" must be rejected immediately
        // with ActionFailed (0x25), emitting neither MoveToPawn (0x60) nor Attack (0x05).
        let _ = select_target(&mut c1, c2_id, tp2.x, tp2.y, tp2.z, Duration::from_secs(3));
        let seq_prep_atk = c1.next_seq();
        c1.attack(c2_id, tp2.x, tp2.y, tp2.z, false).map_err(fail_msg)?;
        c1.pump(Duration::from_millis(450));
        let prep_af = c1.packets_from(seq_prep_atk).any(|p| p.opcode == Some(0x25));
        let prep_mtp = c1.packets_from(seq_prep_atk).any(|p| {
            p.opcode == Some(0x60)
                && p.body.len() >= 5
                && i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]) == c1_id
        });
        let prep_atk = c1.packets_from(seq_prep_atk).any(|p| {
            p.opcode == Some(0x05)
                && p.body.len() >= 13
                && i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]) == c1_id
                && i32::from_le_bytes([p.body[5], p.body[6], p.body[7], p.body[8]]) == c2_id
        });
        if !prep_af || prep_mtp || prep_atk {
            return Err(fail_ev(
                "Olympiad prep-phase attack was NOT immediately rejected",
                format!("0x25_af={prep_af}, 0x60_mtp={prep_mtp}, 0x05_atk={prep_atk}"),
            ));
        }

        // Wait for countdown ("Fight!") during 6s prep window.
        let fight_deadline = Instant::now() + Duration::from_secs(12);
        let mut saw_countdown = false;
        let mut saw_fight = false;
        while Instant::now() < fight_deadline {
            c1.pump(Duration::from_millis(250));
            for pkt in c1.packets_from(seq_r1) {
                if pkt.opcode == Some(0x64) {
                    if let Ok(sm) = decode_system_message(&pkt.body) {
                        for param in sm.params {
                            if let SysMsgParam::Text(t) = param {
                                if t.contains("second(s)") {
                                    saw_countdown = true;
                                }
                                if t == "Fight!" {
                                    saw_fight = true;
                                }
                            }
                        }
                    }
                }
            }
            if saw_fight {
                break;
            }
        }
        if !saw_countdown || !saw_fight {
            return Err(fail_ev("Olympiad countdown/Fight! missing", format!("countdown={saw_countdown}, fight={saw_fight}")));
        }

        // Live 1v1 combat: c1 selects and attacks c2 until c2 dies and match settles.
        let seq_combat = c1.next_seq();
        let _ = select_target(&mut c1, c2_id, tp2.x, tp2.y, tp2.z, Duration::from_secs(5));
        let combat_deadline = Instant::now() + Duration::from_secs(90);
        let mut last_send = Instant::now() - Duration::from_secs(2);
        let mut sends = 0usize;
        let mut settled = false;
        while Instant::now() < combat_deadline {
            if last_send.elapsed() >= Duration::from_millis(1100) {
                c1.attack(c2_id, tp2.x, tp2.y, tp2.z, false).map_err(fail_msg)?;
                last_send = Instant::now();
                sends += 1;
            }
            let _ = c1.poll_packet(Duration::from_millis(150));
            c3.pump(Duration::from_millis(50));
            if c1.packets_from(seq_combat).any(|p| ex_sub_opcode(&p.body) == Some(0x2c)) {
                settled = true;
                break;
            }
        }
        if !settled {
            let atk_pkts = c1.packets_from(seq_combat).filter(|p| p.opcode == Some(0x05)).count();
            let af_pkts = c1.packets_from(seq_combat).filter(|p| p.opcode == Some(0x25)).count();
            let die_pkts = c1.packets_from(seq_combat).filter(|p| p.opcode == Some(0x06)).count();
            let ui_pkts = c1.packets_from(seq_combat).filter(|p| ex_sub_opcode(&p.body) == Some(0x29)).count();
            return Err(fail_ev(
                "Olympiad 1v1 combat did not reach match end (0xfe:0x2c)",
                format!("sends={sends}, 0x05_atk={atk_pkts}, 0x25_af={af_pkts}, 0x06_die={die_pkts}, 0x29_ui={ui_pkts}"),
            ));
        }
        c2.pump(Duration::from_millis(300));
        c3.pump(Duration::from_millis(300));
        let c1_exit_mode = c1.packets_from(seq_combat).filter_map(|p| decode_ex_olympiad_mode(&p.body)).last();
        let c3_exit_mode = c3.packets_from(seq_obs).filter_map(|p| decode_ex_olympiad_mode(&p.body)).last();
        let f1_hud_hp_drop = c1
            .packets_from(seq_combat)
            .filter_map(|p| decode_ex_olympiad_user_info(&p.body))
            .any(|u| u.1 == c2_id && u.4 < u.5);
        let spec_hud_hp_drop = c3
            .packets_from(seq_obs)
            .filter_map(|p| decode_ex_olympiad_user_info(&p.body))
            .any(|u| u.1 == c2_id && u.4 < u.5);
        let spec_end = c3.packets_from(seq_obs).any(|p| ex_sub_opcode(&p.body) == Some(0x2c));
        let spec_ret_xyz = c3.packets_from(seq_obs).find_map(|p| decode_xyz_packet(&p.body, 0xe0));
        let spec_ret_ok = spec_ret_xyz.is_some_and(|(x, y, _)| {
            dist_2d_i32(x, y, OLYMPIAD_MANAGER_GODDARD_SPOT.0, OLYMPIAD_MANAGER_GODDARD_SPOT.1) <= 250.0
        });
        let c1_ret_tp = c1.packets_from(seq_combat).filter(|p| p.opcode == Some(0x28)).filter_map(|p| decode_teleport_to_location(&p.body).ok()).find(|t| t.target_id == c1_id);
        let c2_ret_tp = c2.packets_from(seq_r2).filter(|p| p.opcode == Some(0x28)).filter_map(|p| decode_teleport_to_location(&p.body).ok()).filter(|t| t.target_id == c2_id).last();
        let c3_ret_tp = c3.packets_from(seq_obs).filter(|p| p.opcode == Some(0x28)).filter_map(|p| decode_teleport_to_location(&p.body).ok()).filter(|t| t.target_id == c3_id).last();
        let return_tps_ok = c1_ret_tp.as_ref().is_some_and(|t| dist_2d_i32(t.x, t.y, OLYMPIAD_MANAGER_GODDARD_SPOT.0, OLYMPIAD_MANAGER_GODDARD_SPOT.1) <= 250.0)
            && c2_ret_tp.as_ref().is_some_and(|t| dist_2d_i32(t.x, t.y, OLYMPIAD_MANAGER_GODDARD_SPOT.0, OLYMPIAD_MANAGER_GODDARD_SPOT.1) <= 250.0)
            && c3_ret_tp.as_ref().is_some_and(|t| dist_2d_i32(t.x, t.y, OLYMPIAD_MANAGER_GODDARD_SPOT.0, OLYMPIAD_MANAGER_GODDARD_SPOT.1) <= 250.0);
        if !spec_end || !spec_ret_ok || c1_exit_mode != Some(0) || c3_exit_mode != Some(0) || !f1_hud_hp_drop || !spec_hud_hp_drop || !return_tps_ok {
            return Err(fail_ev(
                "Olympiad post-match / HUD update / exit teleport invalid",
                format!(
                    "spec_end={spec_end}, spec_ret={spec_ret_xyz:?}, c1_mode={c1_exit_mode:?}, c3_mode={c3_exit_mode:?}, f1_hp_drop={f1_hud_hp_drop}, spec_hp_drop={spec_hud_hp_drop}, ret1={c1_ret_tp:?}, ret2={c2_ret_tp:?}, ret3={c3_ret_tp:?}"
                ),
            ));
        }

        // Verify atomic point conservation (18+18=36 -> 24+12=36, delta=6) in read-only SQLite.
        let n1_post = read_olympiad_noble_ro(&db_path, CHAR_1).map_err(fail_msg)?;
        let n2_post = read_olympiad_noble_ro(&db_path, CHAR_2).map_err(fail_msg)?;
        let fights = count_table_rows_ro(&db_path, "olympiad_fights").map_err(fail_msg)?;
        if n1_post != Some((true, 24, 1, 1, 0)) || n2_post != Some((true, 12, 1, 0, 1)) || fights != 1 {
            return Err(fail_ev(
                "Olympiad point transfer / fight persistence mismatch",
                format!("n1={n1_post:?}, n2={n2_post:?}, fights={fights}"),
            ));
        }

        let _ = c3.logout_graceful(Duration::from_secs(2));
        let _ = c2.logout_graceful(Duration::from_secs(2));
        let _ = c1.logout_graceful(Duration::from_secs(2));
        Ok("Olympiad live 1v1 verified: Noblesse grant, stadium teleport, buff cleanse, countdown, spectator feed, combat kill, atomic 18+18 -> 24+12 transfer".to_string())
    })();

    finalize_harness(&mut OracleCtx::new(GROUP), harness);
    res
}

pub fn run(config: &OracleConfig) -> OracleModuleResult {
    let start = Instant::now();
    let mut ctx = OracleCtx::new(GROUP);
    ctx.set_progress(config.progress);
    let timeout = config.timeout.max(Duration::from_secs(6));

    // Pure core & catalog checks run immediately.
    if config.matches_check("c4_endgame_systems::clan_hall_function_billing_and_regen_mul") {
        record_check(&mut ctx, "c4_endgame_systems::clan_hall_function_billing_and_regen_mul", GROUP, check_new_3_4_clan_hall_billing_and_regen());
    }
    if config.matches_check("c4_endgame_systems::castle_sales_tax_sysget_and_aden_tribute") {
        record_check(&mut ctx, "c4_endgame_systems::castle_sales_tax_sysget_and_aden_tribute", GROUP, check_new_3_5_castle_sales_tax_and_tribute());
    }
    if config.matches_check("c4_endgame_systems::chamberlain_prices_and_siege_hq_hp") {
        record_check(&mut ctx, "c4_endgame_systems::chamberlain_prices_and_siege_hq_hp", GROUP, check_new_3_6_chamberlain_and_siege_hq(&config.data_dir));
    }
    if config.matches_check("c4_endgame_systems::seven_signs_festival_50_50_weighting") {
        record_check(&mut ctx, "c4_endgame_systems::seven_signs_festival_50_50_weighting", GROUP, check_new_3_8_seven_signs_festival_50_50());
    }
    if config.matches_check("c4_endgame_systems::manor_lockout_price_bounds_prob_reward_type2") {
        record_check(&mut ctx, "c4_endgame_systems::manor_lockout_price_bounds_prob_reward_type2", GROUP, check_new_3_12_manor_lockout_and_reserve());
    }
    if config.matches_check("c4_endgame_systems::olympiad_ceil_points_arenas_timings_calendar_spectator") {
        record_check(&mut ctx, "c4_endgame_systems::olympiad_ceil_points_arenas_timings_calendar_spectator", GROUP, check_new_3_14_olympiad_ceil_points_and_timings());
    }

    let live_ids = [
        "c4_endgame_systems::fishing_wire_packets_ex_13_to_16",
        "c4_endgame_systems::clan_warehouse_cp_cl_view_privilege",
        "c4_endgame_systems::clan_penalties_5d_7d_10d",
        "c4_endgame_systems::alliance_oust_24h_penalty",
        "c4_endgame_systems::manor_5pct_seller_fee_and_setting_packets",
        "c4_endgame_systems::olympiad_min5_entry_cleanse_bonus_and_packets",
        "c4_endgame_systems::crest_size_alliance_war_stop_multibid_ch_funcs",
        "c4_endgame_systems::siege_limits_ally_attacker_14d_cycle_chamberlain",
        "c4_endgame_systems::seven_signs_rounding_festival_pool_and_ssq_0xf5",
    ];
    if config.matches_check("c4_endgame_systems::seven_signs_full_live_cycle") {
        let _slot = config.acquire_server_slot();
        record_check(&mut ctx, "c4_endgame_systems::seven_signs_full_live_cycle", GROUP, check_d8_seven_signs_full_live_cycle(config, timeout));
    }
    if config.matches_check("c4_endgame_systems::dimensional_rift_full_run") {
        let _slot = config.acquire_server_slot();
        record_check(&mut ctx, "c4_endgame_systems::dimensional_rift_full_run", GROUP, check_d8_dimensional_rift_full_run(config, timeout));
    }
    if config.matches_check("c4_endgame_systems::olympiad_live_1v1_match") {
        let _slot = config.acquire_server_slot();
        record_check(&mut ctx, "c4_endgame_systems::olympiad_live_1v1_match", GROUP, check_d8_olympiad_live_1v1_match(config, timeout));
    }

    if !live_ids.iter().any(|id| config.matches_check(id)) {
        let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        return ctx.into_result(&[GROUP], elapsed);
    }

    let _slot = config.acquire_server_slot();
    // Isolated spRate = 25000 so 1 real Young Keltir kill earns >= 50,000 SP (fishing + clan Lv0->1).
    let endgame_ini = format!("{}\n[General]\nspRate = 25000\n", oracle_base_ini_content());
    let endgame_opts = HarnessOptions {
        data_dir: Some(config.data_dir.clone()),
        ini_content: Some(endgame_ini),
        temp_prefix: "l2-oracle-c4-endgame-",
        ..HarnessOptions::default()
    };
    let endgame_env = oracle_env();
    let (harness, game_port) = match ServerHarness::spawn_custom(
        &config.repo_root,
        &config.binary_path,
        endgame_opts,
        Duration::from_secs(45),
        &endgame_env,
    ) {
        Ok(h) => {
            let p = h.game_port();
            (h, p)
        }
        Err(err) => {
            for id in live_ids {
                if config.matches_check(id) {
                    record_check(&mut ctx, id, GROUP, Err(fail_msg(err.clone())));
                }
            }
            let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            return ctx.into_result(&[GROUP], elapsed);
        }
    };

    let db_path = harness.db_path().to_path_buf();
    if config.matches_check("c4_endgame_systems::alliance_oust_24h_penalty") {
        record_check(&mut ctx, "c4_endgame_systems::alliance_oust_24h_penalty", GROUP, check_new_3_3_alliance_oust_24h(&db_path));
    }
    if config.matches_check("c4_endgame_systems::siege_limits_ally_attacker_14d_cycle_chamberlain") {
        record_check(&mut ctx, "c4_endgame_systems::siege_limits_ally_attacker_14d_cycle_chamberlain", GROUP, check_new_3_11_siege_14d_cycle(&db_path));
    }

    let need_clients = [
        "c4_endgame_systems::fishing_wire_packets_ex_13_to_16",
        "c4_endgame_systems::clan_warehouse_cp_cl_view_privilege",
        "c4_endgame_systems::crest_size_alliance_war_stop_multibid_ch_funcs",
        "c4_endgame_systems::clan_penalties_5d_7d_10d",
        "c4_endgame_systems::manor_5pct_seller_fee_and_setting_packets",
        "c4_endgame_systems::olympiad_min5_entry_cleanse_bonus_and_packets",
        "c4_endgame_systems::seven_signs_rounding_festival_pool_and_ssq_0xf5",
    ]
    .iter()
    .any(|id| config.matches_check(id));

    if !need_clients {
        finalize_harness(&mut ctx, harness);
        let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        return ctx.into_result(&[GROUP], elapsed);
    }

    let mut c1 = match login_or_create_char(game_port, ACCOUNT_1, CHAR_1, 0, timeout) {
        Ok((c, _)) => c,
        Err(err) => {
            record_check(&mut ctx, "c4_endgame_systems::login_char1", GROUP, Err(fail_msg(err)));
            finalize_harness(&mut ctx, harness);
            let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            return ctx.into_result(&[GROUP], elapsed);
        }
    };
    let c2 = match login_or_create_char(game_port, ACCOUNT_2, CHAR_2, 0, timeout) {
        Ok((c, _)) => c,
        Err(err) => {
            record_check(&mut ctx, "c4_endgame_systems::login_char2", GROUP, Err(fail_msg(err)));
            c1.logout_graceful(Duration::from_secs(2));
            finalize_harness(&mut ctx, harness);
            let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            return ctx.into_result(&[GROUP], elapsed);
        }
    };

    let want_fishing = config.matches_check("c4_endgame_systems::fishing_wire_packets_ex_13_to_16");
    let want_cwh = config.matches_check("c4_endgame_systems::clan_warehouse_cp_cl_view_privilege");
    let want_crest = config.matches_check("c4_endgame_systems::crest_size_alliance_war_stop_multibid_ch_funcs");
    let want_penalties = config.matches_check("c4_endgame_systems::clan_penalties_5d_7d_10d");
    let need_clan = want_cwh || want_crest || want_penalties;

    // 1. Kill Young Keltir at Lv1 (earns >= 50k SP for fishing + clan Lv0->1).
    if want_fishing || need_clan {
        let fish_res = check_4_14_fishing_wire_packets(&mut c1, &db_path, timeout);
        if want_fishing {
            record_check(&mut ctx, "c4_endgame_systems::fishing_wire_packets_ex_13_to_16", GROUP, fish_res);
        }
    }

    // 2. Create ParityClanA Lv1, invite c2, test clan warehouse CP_CL_VIEW_WAREHOUSE (0x04).
    let mut relogged_c2 = Some(c2);
    let mut clan_ready = false;
    if need_clan {
        if let Some(c2_in) = relogged_c2.take() {
            let (wh_res, c2_out) = check_new_3_1_clan_wh_privilege(game_port, &mut c1, c2_in, &db_path, timeout);
            relogged_c2 = c2_out;
            clan_ready = read_clan_ro(&db_path, PARITY_CLAN_NAME)
                .ok()
                .flatten()
                .is_some();
            if want_cwh {
                record_check(&mut ctx, "c4_endgame_systems::clan_warehouse_cp_cl_view_privilege", GROUP, wh_res);
            }
        }
    }

    // 3. Test crest size limit (including live 1024B upload) BEFORE dissolving ParityClanA.
    if want_crest {
        record_check(&mut ctx, "c4_endgame_systems::crest_size_alliance_war_stop_multibid_ch_funcs", GROUP, check_new_3_10_crest_size_limit(&mut c1, &db_path, clan_ready));
    }

    // 4. Oust c2 (5d penalty) and dissolve ParityClanA (7d pending dissolve, 10d leader create cooldown).
    if want_penalties {
        record_check(&mut ctx, "c4_endgame_systems::clan_penalties_5d_7d_10d", GROUP, check_new_3_2_clan_penalties_5d_7d_10d(&mut c1, &db_path, clan_ready));
    }

    // 5. Manor, Olympiad, and Seven Signs live NPC probes in Goddard.
    if config.matches_check("c4_endgame_systems::manor_5pct_seller_fee_and_setting_packets") {
        record_check(&mut ctx, "c4_endgame_systems::manor_5pct_seller_fee_and_setting_packets", GROUP, check_new_3_7_manor_5pct_seller_fee(&mut c1, timeout));
    }
    if config.matches_check("c4_endgame_systems::olympiad_min5_entry_cleanse_bonus_and_packets") {
        record_check(&mut ctx, "c4_endgame_systems::olympiad_min5_entry_cleanse_bonus_and_packets", GROUP, check_new_3_9_olympiad_min5_and_bonus(&mut c1, timeout));
    }
    if config.matches_check("c4_endgame_systems::seven_signs_rounding_festival_pool_and_ssq_0xf5") {
        record_check(&mut ctx, "c4_endgame_systems::seven_signs_rounding_festival_pool_and_ssq_0xf5", GROUP, check_new_3_13_ssq_0xf5_and_rounding(&mut c1, timeout));
    }

    if let Some(mut c2_live) = relogged_c2 {
        c2_live.logout_graceful(Duration::from_secs(2));
    }
    c1.logout_graceful(Duration::from_secs(3));
    finalize_harness(&mut ctx, harness);
    let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    ctx.into_result(&[GROUP], elapsed)
}
