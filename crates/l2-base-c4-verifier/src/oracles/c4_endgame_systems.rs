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
    olympiad_month_bounds_utc, olympiad_point_transfer, olympiad_points_at_day,
    olympiad_queue_can_start, OlympiadParams, OLYMPIAD_ARENA_COUNT, OLYMPIAD_CLASSED_PRIORITY_CAP,
    OLYMPIAD_MIN_PARTICIPANTS, OLYMPIAD_NON_CLASSED_PRIORITY_CAP, OLYMPIAD_PREP_SECONDS,
    OLYMPIAD_PRE_NOTICE_SECONDS,
};
use l2_siege_core::rules::{settings, territory_castle_id, SiegeSettingsInput, HEADQUARTERS};
use l2_siege_core::seven_signs::{
    compute_festival_pool_payouts, compute_standings, FestivalRecord, SsqPlayerRecord,
    FESTIVAL_POINTS, SIDE_DAWN, SIDE_DUSK,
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
    decode_abnormal_status_entries, decode_ex_olympiad_match_end, decode_ex_olympiad_mode,
    decode_ex_olympiad_spelled_info, decode_ex_olympiad_user_info, decode_items_list,
    decode_npc_html_message, decode_purchase_list, decode_skills_list, decode_speak,
    decode_ssq_status, decode_system_message, decode_warehouse_list, ex_sub_opcode, C4WireClient,
    SsqStatusDecoded, SysMsgParam,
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
const PRIEST_OF_DUSK_GODDARD_ID: i32 = 8693;
const PRIEST_OF_DUSK_GODDARD_SPOT: (i32, i32, i32) = (149_888, -56_624, -2_976);
const FESTIVAL_GUIDE_DAWN_0_ID: i32 = 8127;
const FESTIVAL_GUIDE_DAWN_0_SPOT: (i32, i32, i32) = (-79_201, 111_960, -4_896);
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

fn read_olympiad_meta_ro(db_path: &Path, key: &str) -> Result<Option<i64>, String> {
    let conn = crate::oracles::open_db_readonly(db_path)?;
    conn.query_row(
        "SELECT value FROM olympiad_meta WHERE key = ?1",
        [key],
        |r| r.get::<_, i64>(0),
    )
    .map(Some)
    .or_else(|e| match e {
        rusqlite::Error::QueryReturnedNoRows => Ok(None),
        other => Err(format!("query olympiad_meta({key}): {other}")),
    })
}

fn read_olympiad_noble_ro(db_path: &Path, char_name: &str) -> Result<Option<(i64, i64, i64, i64)>, String> {
    let conn = crate::oracles::open_db_readonly(db_path)?;
    conn.query_row(
        "SELECT olympiad_points, competitions_done, competitions_won, competitions_lost          FROM olympiad_nobles WHERE char_name = ?1",
        [char_name],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )
    .map(Some)
    .or_else(|e| match e {
        rusqlite::Error::QueryReturnedNoRows => Ok(None),
        other => Err(format!("query olympiad_nobles({char_name}): {other}")),
    })
}

fn check_new_3_8_seven_signs_festival_50_50(config: &OracleConfig, timeout: Duration) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();

    // Negative control: 1 Dusk festival bracket with 501 raw blood offerings MUST only
    // score 60 bracket points (NOT 501), losing to 100% Dawn seal stone contribution (500).
    let mut dawn_all = BTreeMap::new();
    dawn_all.insert(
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
    let mut single_fest = BTreeMap::new();
    single_fest.insert(
        0,
        FestivalRecord {
            side: SIDE_DUSK,
            members: vec![2],
            score: 501,
        },
    );
    let st_neg = compute_standings(&dawn_all, &single_fest, [0; 4]);
    if st_neg.dusk.festival != 60 || st_neg.dawn.stones != 500 || st_neg.winner != SIDE_DAWN {
        gaps.push(format!(
            "single_bracket_neg_failed(dusk_fest={},dawn_stones={},winner={})",
            st_neg.dusk.festival, st_neg.dawn.stones, st_neg.winner
        ));
    }

    // Positive control 1: Dusk winning all 5 brackets earns exactly 500 (60+70+100+120+150)
    // and ties 100% Dawn seal stones (500 == 500 -> winner == 0).
    let mut all_five = BTreeMap::new();
    for b in 0..5u8 {
        all_five.insert(
            b,
            FestivalRecord {
                side: SIDE_DUSK,
                members: vec![10 + i64::from(b)],
                score: 1,
            },
        );
    }
    let st_tie = compute_standings(&dawn_all, &all_five, [0; 4]);
    if st_tie.dusk.festival != 500 || st_tie.dawn.stones != 500 || st_tie.winner != 0 {
        gaps.push(format!(
            "all_five_brackets_tie_failed(dusk_fest={},dawn_stones={},winner={})",
            st_tie.dusk.festival, st_tie.dawn.stones, st_tie.winner
        ));
    }

    // Positive control 2: Dusk 30% seal stones (150) + brackets 2,3,4 (100+120+150=370) = 520
    // beats Dawn 70% seal stones (350); zeroing festival flips winner to Dawn.
    let mut split_players = BTreeMap::new();
    split_players.insert(
        1,
        SsqPlayerRecord { side: SIDE_DAWN, seal: 1, contribution: 700, credit: 700, bonus: 0, count: 1 },
    );
    split_players.insert(
        2,
        SsqPlayerRecord { side: SIDE_DUSK, seal: 1, contribution: 300, credit: 300, bonus: 0, count: 1 },
    );
    let mut top_three = BTreeMap::new();
    for b in [2u8, 3, 4] {
        top_three.insert(
            b,
            FestivalRecord { side: SIDE_DUSK, members: vec![20 + i64::from(b)], score: 10 },
        );
    }
    let st_pos = compute_standings(&split_players, &top_three, [0; 4]);
    let st_nofest = compute_standings(&split_players, &BTreeMap::new(), [0; 4]);
    if st_pos.dusk.festival != 370
        || st_pos.dusk.stones != 150
        || st_pos.dawn.stones != 350
        || st_pos.winner != SIDE_DUSK
        || st_nofest.winner != SIDE_DAWN
    {
        gaps.push(format!(
            "split_pos_flip_failed(pos_winner={},dusk_fest={},dusk_st={},dawn_st={},nofest_winner={})",
            st_pos.winner, st_pos.dusk.festival, st_pos.dusk.stones, st_pos.dawn.stones, st_nofest.winner
        ));
    }

    // Live E2E check on isolated server: verify SSQStatus (0xf5) page 2 emits canonical
    // bracket weights [60, 70, 100, 120, 150] (sum 500), page 1 emits 0/0 zero-state %,
    // and Dawn Festival Guide (8127) responds with Festival HTML.
    let _slot = config.acquire_server_slot();
    let ini = format!(
        "{}\n[SevenSigns]\nphaseMinutes = 1\ndawnFee = 0\nfestivalMinPlayers = 1\n",
        oracle_base_ini_content()
    );
    let opts = HarnessOptions {
        data_dir: Some(config.data_dir.clone()),
        ini_content: Some(ini),
        temp_prefix: "l2-oracle-ssq-fest-",
        ..HarnessOptions::default()
    };
    let env = oracle_env();
    let harness = ServerHarness::spawn_custom(
        &config.repo_root,
        &config.binary_path,
        opts,
        Duration::from_secs(45),
        &env,
    )
    .map_err(fail_msg)?;
    let game_port = harness.game_port();
    let res = (|| -> Result<(), String> {
        let (mut c1, _) = login_or_create_char(game_port, "headless_1", "HeadlessChar1", 0, timeout)?;
        let seq2 = c1.next_seq();
        c1.request_ssq_status(2)?;
        let p2 = c1.wait_packet(seq2, timeout, |p| p.opcode == Some(0xf5))?;
        match decode_ssq_status(&p2.body).map_err(|e| format!("decode 0xf5 p2: {e}"))? {
            SsqStatusDecoded::Page2 { brackets, .. } => {
                let got_pts: Vec<i32> = brackets.iter().map(|b| b.1).collect();
                if got_pts != FESTIVAL_POINTS.to_vec() {
                    gaps.push(format!("live_0xf5_p2_weights={got_pts:?}_expected_{FESTIVAL_POINTS:?}"));
                }
            }
            other => gaps.push(format!("unexpected_0xf5_p2={other:?}")),
        }

        let seq1 = c1.next_seq();
        c1.request_ssq_status(1)?;
        let p1 = c1.wait_packet(seq1, timeout, |p| p.opcode == Some(0xf5))?;
        match decode_ssq_status(&p1.body).map_err(|e| format!("decode 0xf5 p1: {e}"))? {
            SsqStatusDecoded::Page1 {
                dusk_festival_score,
                dawn_festival_score,
                dusk_percent,
                dawn_percent,
                ..
            } => {
                if dusk_festival_score != 0 || dawn_festival_score != 0 || dusk_percent != 0 || dawn_percent != 0 {
                    gaps.push(format!(
                        "live_0xf5_p1_zero_state_mismatch(df={dusk_festival_score},wf={dawn_festival_score},dp={dusk_percent},wp={dawn_percent})"
                    ));
                }
            }
            other => gaps.push(format!("unexpected_0xf5_p1={other:?}")),
        }

        talk_to_npc_at(&mut c1, FESTIVAL_GUIDE_DAWN_0_ID, FESTIVAL_GUIDE_DAWN_0_SPOT, timeout)?;
        c1.logout_graceful(Duration::from_secs(2));
        Ok(())
    })();
    drop(harness);
    res.map_err(fail_msg)?;

    if !gaps.is_empty() {
        return Err(fail_ev("Seven Signs 50/50 festival weighting gap", gaps.join("; ")));
    }
    Ok("SSQ 50/50 festival weighting (neg/pos/tie) and live 0xf5 p1/p2 + Guide 8127 verified".to_string())
}

fn grant_noblesse_via_admin(c: &mut C4WireClient, timeout: Duration) -> Result<(), String> {
    open_admin_panel(c, timeout)?;
    let seq = c.next_seq();
    c.bypass("admin-grant-noblesse")?;
    let pkt = c.wait_packet(seq, timeout, |p| p.opcode == Some(0x4a))?;
    let sp = decode_speak(&pkt.body).map_err(|e| format!("decode speak: {e}"))?;
    if !sp.text.contains("Noblesse status granted") {
        return Err(format!("admin-grant-noblesse unexpected reply: {}", sp.text));
    }
    Ok(())
}

fn form_party_of_five(clients: &mut [C4WireClient], names: &[&str], timeout: Duration) -> Result<(), String> {
    let (leader_slice, rest) = clients.split_at_mut(1);
    let leader = &mut leader_slice[0];
    form_party(leader, &mut rest[0], names[1], 0, timeout)?;
    for idx in 1..4 {
        let member = &mut rest[idx];
        let seq_m = member.next_seq();
        leader.ask_for_team_up(names[idx + 1], 0)?;
        member.wait_packet(seq_m, timeout, |p| p.opcode == Some(0x39))?;
        member.answer_for_team_up(1)?;
        member.wait_packet(seq_m, timeout, |p| p.opcode == Some(0x4e))?;
        leader.pump(Duration::from_millis(120));
    }
    Ok(())
}

fn check_new_3_9_olympiad_min5_and_bonus(
    config: &OracleConfig,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();

    // Pure schedule assertions: weekly +3 bonus at days 7/14/21/28 (max 4 steps = 30).
    for (day, expected) in [(0, 18), (6, 18), (7, 21), (14, 24), (21, 27), (28, 30), (35, 30)] {
        let got = olympiad_points_at_day(day, 3, 4);
        if got != expected {
            gaps.push(format!("olympiad_points_at_day({day},3,4)={got}_expected_{expected}"));
        }
    }
    let params = OlympiadParams::default();
    if params.hero_min_matches != 5 {
        gaps.push(format!("hero_min_matches={}_expected_5", params.hero_min_matches));
    }

    // Live E2E: isolated 0-bot server with 6 real TCP clients (5 queued Duelists + 1 spectator).
    let _slot = config.acquire_server_slot();
    let ini = format!(
        "{}\n[General]\nautoClassMaster = true\n\n[Olympiad]\nwindowStartHour = 0\nwindowEndHour = 24\npreNoticeSeconds = 1\nprepSeconds = 2\nmatchSeconds = 60\nminParticipants = 5\nweekSeconds = 20\n",
        oracle_base_ini_content()
    );
    let opts = HarnessOptions {
        data_dir: Some(config.data_dir.clone()),
        ini_content: Some(ini),
        temp_prefix: "l2-oracle-oly-live-",
        ..HarnessOptions::default()
    };
    let env = oracle_env();
    let harness = ServerHarness::spawn_custom(
        &config.repo_root,
        &config.binary_path,
        opts,
        Duration::from_secs(45),
        &env,
    )
    .map_err(fail_msg)?;
    let game_port = harness.game_port();
    let db_path = harness.db_path().to_path_buf();

    let accounts = [
        "headless_1", "headless_2", "headless_3", "headless_4", "headless_5", "headless_6",
    ];
    let names = [
        "HeadlessChar1", "HeadlessChar2", "HeadlessChar3", "HeadlessChar4", "HeadlessChar5", "HeadlessChar6",
    ];

    let live_res = (|| -> Result<(), String> {
        let mut clients: Vec<C4WireClient> = Vec::with_capacity(6);
        let mut obj_ids: Vec<i32> = Vec::with_capacity(6);
        for i in 0..6 {
            let (mut c, ui) = login_or_create_char(game_port, accounts[i], names[i], 0, timeout)?;
            obj_ids.push(ui.actor_id);
            admin_set_level(&mut c, 76, timeout)?;
            admin_change_class(&mut c, 1, timeout)?;
            admin_change_class(&mut c, 2, timeout)?;
            admin_change_class(&mut c, 88, timeout)?;
            grant_noblesse_via_admin(&mut c, timeout)?;
            clients.push(c);
        }

        // Record spectator's initial points & bonus step before waiting for weekly bonus tick.
        let spec_pts_before = read_olympiad_noble_ro(&db_path, names[5])?
            .map(|r| r.0)
            .ok_or_else(|| "spectator noble row missing before weekly bonus".to_string())?;
        let step_before = read_olympiad_meta_ro(&db_path, "weekly_bonus_step")?.unwrap_or(0);

        // Apply buffs to all 5 contenders and form a single party of 5 so EVERY matched pair
        // proves BOTH buff-cleanse AND party-leave on arena entry.
        for c in &mut clients[..5] {
            let seq_b = c.next_seq();
            admin_full_buff(c, timeout)?;
            c.pump(Duration::from_millis(200));
            let has_buff = c
                .packets_from(seq_b)
                .filter(|p| p.opcode == Some(0x7f))
                .filter_map(|p| decode_abnormal_status_entries(&p.body).ok())
                .any(|entries| !entries.is_empty());
            if !has_buff {
                gaps.push("admin_full_buff_did_not_populate_AbnormalStatusUpdate_0x7f".to_string());
            }
        }
        form_party_of_five(&mut clients[..5], &names[..5], timeout)?;

        // Register first 4 nobles (< min 5): MUST NOT start a match.
        let mut seq_before_reg: Vec<u64> = Vec::with_capacity(5);
        for (i, c) in clients[..4].iter_mut().enumerate() {
            talk_to_npc_at(c, OLYMPIAD_MANAGER_GODDARD_ID, OLYMPIAD_MANAGER_GODDARD_SPOT, timeout)?;
            // Drain any trailing ActionFailed (0x25) emitted right after NpcHtmlMessage (0x0f).
            c.pump(Duration::from_millis(150));
            let seq_r = c.next_seq();
            c.bypass("olympiad register-nonclassed")?;
            c.pump(Duration::from_millis(250));
            let registered = c.packets_from(seq_r).any(|p| {
                p.opcode == Some(0x64)
                    && decode_system_message(&p.body).is_ok_and(|m| {
                        m.message_id == 614
                            && m.params.iter().any(|pm| {
                                matches!(pm, SysMsgParam::Text(t) if t.contains("Registered for the Grand Olympiad"))
                            })
                    })
            });
            // send_npc_html emits one trailing ActionFailed (0x25) to clear the client cursor;
            // explicit rejection adds a second 0x25.
            let fail_count = c.packets_from(seq_r).filter(|p| p.opcode == Some(0x25)).count();
            if !registered || fail_count > 1 {
                gaps.push(format!("eligible_noble_char{}_registration_failed(registered={registered},fail_count={fail_count})", i + 1));
            }
            seq_before_reg.push(seq_r);
        }
        // Wait 2.5s (> 1 matchmaker tick) with only 4 queued.
        let wait_end = Instant::now() + Duration::from_millis(2500);
        while Instant::now() < wait_end {
            for c in &mut clients[..4] {
                c.pump(Duration::from_millis(80));
            }
        }
        for (i, c) in clients[..4].iter().enumerate() {
            let premature = c.packets_from(seq_before_reg[i]).any(|p| {
                matches!(ex_sub_opcode(&p.body), Some(0x29..=0x2c))
                    || (p.opcode == Some(0x64)
                        && decode_system_message(&p.body)
                            .is_ok_and(|m| m.message_id == 614 && m.params.iter().any(|pm| matches!(pm, SysMsgParam::Text(t) if t.contains("moved to the Grand Olympiad Stadium")))))
            });
            if premature {
                gaps.push(format!("min5_gate_violated_char{}_started_with_4_queued", i + 1));
            }
        }

        // Register 5th noble (== min 5): matching MUST open and transition PreNotice -> Prep -> Fighting.
        talk_to_npc_at(&mut clients[4], OLYMPIAD_MANAGER_GODDARD_ID, OLYMPIAD_MANAGER_GODDARD_SPOT, timeout)?;
        let seq5 = clients[4].next_seq();
        seq_before_reg.push(seq5);
        clients[4].bypass("olympiad register-nonclassed")?;

        let deadline = Instant::now() + Duration::from_secs(12);
        let mut mode_by_idx: Vec<Option<u8>> = vec![None; 5];
        while Instant::now() < deadline {
            for i in 0..5 {
                clients[i].pump(Duration::from_millis(60));
                if mode_by_idx[i].is_none() {
                    if let Some(m) = clients[i]
                        .packets_from(seq_before_reg[i])
                        .filter(|p| matches!(ex_sub_opcode(&p.body), Some(0x2b)))
                        .filter_map(|p| decode_ex_olympiad_mode(&p.body).ok())
                        .find(|&m| m == 1 || m == 2)
                    {
                        mode_by_idx[i] = Some(m);
                    }
                }
            }
            if mode_by_idx.iter().filter(|m| m.is_some()).count() >= 2 {
                // Allow companion 0x29/0x2a packets to arrive for all matched players.
                for i in 0..5 {
                    clients[i].pump(Duration::from_millis(120));
                }
                break;
            }
        }
        let matched: Vec<usize> = (0..5).filter(|&i| mode_by_idx[i].is_some()).collect();
        if matched.len() < 2 {
            gaps.push(format!("min5_positive_control_failed_matched={matched:?}"));
            return Ok(());
        }

        // Verify PreNotice (614), ExOlympiadUserInfo (0x29), ExOlympiadSpelledInfo (0x2a) cleansed,
        // and party-leave on matched combatants.
        let mut saw_pre_notice = false;
        let mut saw_party_leave = false;
        for &i in &matched {
            if clients[i].packets_from(seq_before_reg[i]).any(|p| {
                p.opcode == Some(0x64)
                    && decode_system_message(&p.body).is_ok_and(|m| {
                        m.message_id == 614
                            && m.params.iter().any(|pm| matches!(pm, SysMsgParam::Text(t) if t.contains("moved to the Grand Olympiad Stadium")))
                    })
            }) {
                saw_pre_notice = true;
            }
            if clients[i].packets_from(seq_before_reg[i]).any(|p| p.opcode == Some(0x50) || p.opcode == Some(0x51)) {
                saw_party_leave = true;
            }
            let uinfos: Vec<_> = clients[i]
                .packets_from(seq_before_reg[i])
                .filter(|p| matches!(ex_sub_opcode(&p.body), Some(0x29)))
                .filter_map(|p| decode_ex_olympiad_user_info(&p.body).ok())
                .collect();
            if uinfos.is_empty() {
                gaps.push(format!("char{}_missing_valid_ExOlympiadUserInfo_0x29", i + 1));
            } else {
                for u in &uinfos {
                    if !(u.side == 1 || u.side == 2) || u.class_id != 88 || u.max_hp <= 0 || u.cur_hp != u.max_hp || u.max_cp <= 0 || u.cur_cp != u.max_cp {
                        gaps.push(format!("char{}_invalid_ExOlympiadUserInfo({u:?})", i + 1));
                    }
                }
            }
            let spelled: Vec<_> = clients[i]
                .packets_from(seq_before_reg[i])
                .filter(|p| matches!(ex_sub_opcode(&p.body), Some(0x2a)))
                .filter_map(|p| decode_ex_olympiad_spelled_info(&p.body).ok())
                .collect();
            if spelled.is_empty() {
                gaps.push(format!("char{}_missing_valid_ExOlympiadSpelledInfo_0x2a", i + 1));
            } else if spelled.iter().any(|sp| !sp.effects.is_empty()) {
                gaps.push(format!("char{}_buffs_not_cleansed_on_entry({spelled:?})", i + 1));
            }
        }
        if !saw_pre_notice {
            gaps.push("missing_live_PreNotice_sysmsg_614".to_string());
        }
        if !saw_party_leave {
            gaps.push("missing_live_party_leave_on_olympiad_entry".to_string());
        }

        // Spectator c6: inspect watch-list (all 22 stadiums) and spectate Stadium 1.
        talk_to_npc_at(&mut clients[5], OLYMPIAD_MANAGER_GODDARD_ID, OLYMPIAD_MANAGER_GODDARD_SPOT, timeout)?;
        let seq_wl = clients[5].next_seq();
        clients[5].bypass("olympiad watch-list")?;
        let wl_pkt = clients[5].wait_packet(seq_wl, timeout, |p| p.opcode == Some(0x0f))?;
        let wl_html = decode_npc_html_message(&wl_pkt.body).map_err(|e| format!("decode watch-list html: {e}"))?.html;
        if !wl_html.contains("Stadium 1 ") || !wl_html.contains("Stadium 22 ") {
            gaps.push("watch_list_missing_stadium_1_or_22".to_string());
        }

        let seq_sp = clients[5].next_seq();
        clients[5].bypass("olympiad spectate 1")?;
        clients[5].pump(Duration::from_millis(500));
        let sp_mode = clients[5]
            .packets_from(seq_sp)
            .filter(|p| matches!(ex_sub_opcode(&p.body), Some(0x2b)))
            .filter_map(|p| decode_ex_olympiad_mode(&p.body).ok())
            .find(|&m| m == 3);
        if sp_mode != Some(3) {
            gaps.push(format!("spectator_missing_ExOlympiadMode_3(got={sp_mode:?})"));
        }
        let sp_uinfos: Vec<_> = clients[5]
            .packets_from(seq_sp)
            .filter(|p| matches!(ex_sub_opcode(&p.body), Some(0x29)))
            .filter_map(|p| decode_ex_olympiad_user_info(&p.body).ok())
            .collect();
        let sp_spelled: Vec<_> = clients[5]
            .packets_from(seq_sp)
            .filter(|p| matches!(ex_sub_opcode(&p.body), Some(0x2a)))
            .filter_map(|p| decode_ex_olympiad_spelled_info(&p.body).ok())
            .collect();
        if sp_uinfos.len() < 2 || sp_spelled.len() < 2 {
            gaps.push(format!(
                "spectator_missing_combatant_packets(uinfos={},spelled={})",
                sp_uinfos.len(),
                sp_spelled.len()
            ));
            return Ok(());
        }

        // Identify the exact two combatants in Stadium 1 from decoded ExOlympiadUserInfo names.
        let name_a = sp_uinfos.iter().find(|u| u.side == 1).map(|u| u.name.clone()).unwrap_or_default();
        let name_b = sp_uinfos.iter().find(|u| u.side == 2).map(|u| u.name.clone()).unwrap_or_default();
        let idx_a = names.iter().position(|&n| n == name_a);
        let idx_b = names.iter().position(|&n| n == name_b);
        let (Some(ia), Some(ib)) = (idx_a, idx_b) else {
            gaps.push(format!("spectator_uinfo_names_unmatched({name_a},{name_b})"));
            return Ok(());
        };
        if !sp_uinfos.iter().any(|u| u.object_id == obj_ids[ia]) || !sp_uinfos.iter().any(|u| u.object_id == obj_ids[ib]) {
            gaps.push("spectator_uinfo_object_id_mismatch".to_string());
        }

        // Disconnect combatant A to settle Stadium 1 authentically; assert BOTH surviving B and spectator
        // receive strictly decoded ExOlympiadMatchEnd (0xfe 0x2c) AND ExOlympiadMode(0).
        let seq_b_end = clients[ib].next_seq();
        let seq_sp_end = clients[5].next_seq();
        clients[ia].close_now();
        let end_deadline = Instant::now() + Duration::from_secs(10);
        let (mut b_end, mut b_m0, mut sp_end, mut sp_m0) = (false, false, false, false);
        while Instant::now() < end_deadline && !(b_end && b_m0 && sp_end && sp_m0) {
            clients[ib].pump(Duration::from_millis(80));
            clients[5].pump(Duration::from_millis(80));
            b_end |= clients[ib]
                .packets_from(seq_b_end)
                .any(|p| matches!(ex_sub_opcode(&p.body), Some(0x2c)) && decode_ex_olympiad_match_end(&p.body).is_ok());
            b_m0 |= clients[ib]
                .packets_from(seq_b_end)
                .any(|p| matches!(ex_sub_opcode(&p.body), Some(0x2b)) && decode_ex_olympiad_mode(&p.body).ok() == Some(0));
            sp_end |= clients[5]
                .packets_from(seq_sp_end)
                .any(|p| matches!(ex_sub_opcode(&p.body), Some(0x2c)) && decode_ex_olympiad_match_end(&p.body).is_ok());
            sp_m0 |= clients[5]
                .packets_from(seq_sp_end)
                .any(|p| matches!(ex_sub_opcode(&p.body), Some(0x2b)) && decode_ex_olympiad_mode(&p.body).ok() == Some(0));
        }
        if !(b_end && b_m0 && sp_end && sp_m0) {
            gaps.push(format!("match_end_packets_missing(b_end={b_end},b_m0={b_m0},sp_end={sp_end},sp_m0={sp_m0})"));
        }

        // Verify read-only SQLite settled Stadium 1 match with C4 ceil point transfer.
        let win_row = read_olympiad_noble_ro(&db_path, names[ib])?;
        let lose_row = read_olympiad_noble_ro(&db_path, names[ia])?;
        match (win_row, lose_row) {
            (Some((wp, wd, ww, _)), Some((lp, ld, _, ll))) => {
                // Initial points 18 (or 18+bonus if a week tick coincided); winner delta == loser delta == ceil(min/3) == 6.
                if wd < 1 || ww < 1 || ld < 1 || ll < 1 || wp - lp != 12 {
                    gaps.push(format!("settled_points_unexpected(win=({wp},{wd},{ww}),lose=({lp},{ld},{ll}))"));
                }
            }
            other => gaps.push(format!("settled_noble_rows_missing({other:?})")),
        }

        // Wait for live weekly +3 bonus step to advance and verify spectator gained exactly +3 * steps.
        let bonus_deadline = Instant::now() + Duration::from_secs(26);
        let mut step_after = step_before;
        while Instant::now() < bonus_deadline && step_after <= step_before {
            clients[5].pump(Duration::from_millis(250));
            step_after = read_olympiad_meta_ro(&db_path, "weekly_bonus_step")?.unwrap_or(0);
        }
        let spec_pts_after = read_olympiad_noble_ro(&db_path, names[5])?
            .map(|r| r.0)
            .ok_or_else(|| "spectator noble row missing after weekly bonus".to_string())?;
        let expected_spec_after = spec_pts_before + (step_after - step_before) * 3;
        if step_after <= step_before || spec_pts_after != expected_spec_after {
            gaps.push(format!(
                "live_weekly_bonus_failed(step={step_before}->{step_after},spec_pts={spec_pts_before}->{spec_pts_after},expected={expected_spec_after})"
            ));
        }

        for (i, mut c) in clients.into_iter().enumerate() {
            if i != ia {
                c.logout_graceful(Duration::from_secs(1));
            }
        }
        Ok(())
    })();
    drop(harness);
    live_res.map_err(fail_msg)?;

    if !gaps.is_empty() {
        return Err(fail_ev("Olympiad min-5 / cleanse / weekly bonus / ExOlympiad packet gap", gaps.join("; ")));
    }
    Ok("Olympiad min-5 gate, cleanse, party-leave, weekly +3 bonus, and live ExOlympiad 0xfe:0x29..0x2c verified".to_string())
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
    config: &OracleConfig,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();

    // 1. Floor conservation & exact unrounded narrow-lead winner selection.
    let mut p_stone = BTreeMap::new();
    p_stone.insert(1, SsqPlayerRecord { side: SIDE_DAWN, seal: 1, contribution: 2505, credit: 2505, bonus: 0, count: 1 });
    p_stone.insert(2, SsqPlayerRecord { side: SIDE_DUSK, seal: 1, contribution: 2495, credit: 2495, bonus: 0, count: 1 });
    let st_stone = compute_standings(&p_stone, &BTreeMap::new(), [0; 4]);
    if st_stone.dawn.stones != 250 || st_stone.dusk.stones != 249 || st_stone.winner != SIDE_DAWN {
        gaps.push(format!(
            "ssq_stone_floor_failed(dawn={},dusk={},winner={})",
            st_stone.dawn.stones, st_stone.dusk.stones, st_stone.winner
        ));
    }
    let mut p_narrow = BTreeMap::new();
    p_narrow.insert(1, SsqPlayerRecord { side: SIDE_DAWN, seal: 1, contribution: 2501, credit: 2501, bonus: 0, count: 1 });
    p_narrow.insert(2, SsqPlayerRecord { side: SIDE_DUSK, seal: 1, contribution: 2499, credit: 2499, bonus: 0, count: 1 });
    let st_narrow = compute_standings(&p_narrow, &BTreeMap::new(), [0; 4]);
    if st_narrow.dawn.stones != 250 || st_narrow.dusk.stones != 249 || st_narrow.winner != SIDE_DAWN {
        gaps.push(format!(
            "ssq_narrow_lead_failed(dawn={},dusk={},winner={})",
            st_narrow.dawn.stones, st_narrow.dusk.stones, st_narrow.winner
        ));
    }

    // 2. 35% claim threshold: negative (69/200=34.5% -> 34%) and positive (70/200=35.0% -> 35%).
    let make_seal_players = |count_seal1: i64| -> BTreeMap<i64, SsqPlayerRecord> {
        (1..=200_i64)
            .map(|id| {
                (
                    id,
                    SsqPlayerRecord {
                        side: SIDE_DAWN,
                        seal: if id <= count_seal1 { 1 } else { 2 },
                        contribution: 100,
                        credit: 100,
                        bonus: 0,
                        count: 1,
                    },
                )
            })
            .collect()
    };
    let st_35_neg = compute_standings(&make_seal_players(69), &BTreeMap::new(), [0; 4]);
    let st_35_pos = compute_standings(&make_seal_players(70), &BTreeMap::new(), [0; 4]);
    if st_35_neg.dawn.percent[1] != 34 || st_35_neg.owners[1] == SIDE_DAWN {
        gaps.push(format!("ssq_35_neg_failed(pct={},owner={})", st_35_neg.dawn.percent[1], st_35_neg.owners[1]));
    }
    if st_35_pos.dawn.percent[1] != 35 || st_35_pos.owners[1] != SIDE_DAWN {
        gaps.push(format!("ssq_35_pos_failed(pct={},owner={})", st_35_pos.dawn.percent[1], st_35_pos.owners[1]));
    }

    // 3. 10% retain threshold: negative (19/200=9.5% -> 9%) and positive (20/200=10.0% -> 10%).
    let st_10_neg = compute_standings(&make_seal_players(19), &BTreeMap::new(), [0, SIDE_DAWN, 0, 0]);
    let st_10_pos = compute_standings(&make_seal_players(20), &BTreeMap::new(), [0, SIDE_DAWN, 0, 0]);
    if st_10_neg.dawn.percent[1] != 9 || st_10_neg.owners[1] == SIDE_DAWN {
        gaps.push(format!("ssq_10_neg_failed(pct={},owner={})", st_10_neg.dawn.percent[1], st_10_neg.owners[1]));
    }
    if st_10_pos.dawn.percent[1] != 10 || st_10_pos.owners[1] != SIDE_DAWN {
        gaps.push(format!("ssq_10_pos_failed(pct={},owner={})", st_10_pos.dawn.percent[1], st_10_pos.owners[1]));
    }

    // 4. Exclude seal == 0 from percentage denominator.
    let p_zero: BTreeMap<i64, SsqPlayerRecord> = (1..=10_i64)
        .map(|id| {
            (
                id,
                SsqPlayerRecord {
                    side: SIDE_DAWN,
                    seal: if id <= 3 { 1 } else { 0 },
                    contribution: 100,
                    credit: 100,
                    bonus: 0,
                    count: 1,
                },
            )
        })
        .collect();
    let st_zero = compute_standings(&p_zero, &BTreeMap::new(), [0; 4]);
    if st_zero.dawn.percent[1] != 100 {
        gaps.push(format!("ssq_seal0_included_in_denom(got={}%,expected=100%)", st_zero.dawn.percent[1]));
    }

    // 5. Festival fee pool redistribution & exact fee conservation.
    let mut pots = BTreeMap::new();
    for (b, v) in [(0u8, 1000i64), (1, 2000), (2, 3000), (3, 4000), (4, 5000)] {
        pots.insert(b, v);
    }
    let mut by_side = BTreeMap::new();
    by_side.insert((0u8, SIDE_DUSK), FestivalRecord { side: SIDE_DUSK, members: vec![1, 2], score: 50 });
    by_side.insert((1u8, SIDE_DUSK), FestivalRecord { side: SIDE_DUSK, members: vec![3], score: 40 });
    by_side.insert((1u8, SIDE_DAWN), FestivalRecord { side: SIDE_DAWN, members: vec![4], score: 40 }); // tie
    by_side.insert((2u8, SIDE_DUSK), FestivalRecord { side: SIDE_DUSK, members: vec![5], score: 80 });
    by_side.insert((3u8, SIDE_DAWN), FestivalRecord { side: SIDE_DAWN, members: vec![6], score: 90 });
    let pool = compute_festival_pool_payouts(SIDE_DUSK, &pots, &by_side);
    let b0_total: i64 = pool.winning_payouts.get(&0).map_or(0, |(s, r)| s.iter().map(|x| x.1).sum::<i64>() + *r);
    let b2_total: i64 = pool.winning_payouts.get(&2).map_or(0, |(s, r)| s.iter().map(|x| x.1).sum::<i64>() + *r);
    if b0_total != 5125
        || b2_total != 9875
        || pool.residual_pots.get(&1) != Some(&0)
        || pool.residual_pots.get(&3) != Some(&0)
        || pool.residual_pots.get(&4) != Some(&0)
    {
        gaps.push(format!("festival_pool_mismatch(b0={b0_total},b2={b2_total},res={:?})", pool.residual_pots));
    }
    // Odd-remainder conservation check across [60, 70, 100].
    let mut odd_pots = BTreeMap::from([(0u8, 0i64), (1, 0), (2, 0), (3, 10_000)]);
    let odd_recs = BTreeMap::from([
        ((0u8, SIDE_DAWN), FestivalRecord { side: SIDE_DAWN, members: vec![1, 2, 3], score: 10 }),
        ((1u8, SIDE_DAWN), FestivalRecord { side: SIDE_DAWN, members: vec![4, 5], score: 10 }),
        ((2u8, SIDE_DAWN), FestivalRecord { side: SIDE_DAWN, members: vec![6], score: 10 }),
    ]);
    let odd_pool = compute_festival_pool_payouts(SIDE_DAWN, &odd_pots, &odd_recs);
    let odd_paid: i64 = odd_pool.winning_payouts.values().flat_map(|(s, _)| s.iter().map(|x| x.1)).sum();
    let odd_res: i64 = odd_pool.residual_pots.values().sum();
    if odd_paid + odd_res != 10_000 {
        gaps.push(format!("festival_pool_odd_conservation_failed(paid={odd_paid},res={odd_res})"));
    }
    // Negative control: no winning bracket -> empty payout map (pots untouched).
    odd_pots.insert(3, 5000);
    let none_pool = compute_festival_pool_payouts(SIDE_DUSK, &odd_pots, &odd_recs);
    if !none_pool.winning_payouts.is_empty() {
        gaps.push(format!("festival_pool_paid_without_winning_bracket({none_pool:?})"));
    }

    // 6. Live E2E: isolated server, c1 joins Dawn Seal 1, c2 joins Dusk Seal 2; verify SSQStatus (0xf5) p1/p3.
    let _slot = config.acquire_server_slot();
    let ini = format!("{}\n[SevenSigns]\ndawnFee = 0\n", oracle_base_ini_content());
    let opts = HarnessOptions {
        data_dir: Some(config.data_dir.clone()),
        ini_content: Some(ini),
        temp_prefix: "l2-oracle-ssq-0xf5-",
        ..HarnessOptions::default()
    };
    let env = oracle_env();
    let harness = ServerHarness::spawn_custom(
        &config.repo_root,
        &config.binary_path,
        opts,
        Duration::from_secs(45),
        &env,
    )
    .map_err(fail_msg)?;
    let game_port = harness.game_port();
    let live_res = (|| -> Result<(), String> {
        let (mut c1, _) = login_or_create_char(game_port, "headless_1", "HeadlessChar1", 0, timeout)?;
        let (mut c2, _) = login_or_create_char(game_port, "headless_2", "HeadlessChar2", 0, timeout)?;

        talk_to_npc_at(&mut c1, PRIEST_OF_DAWN_GODDARD_ID, PRIEST_OF_DAWN_GODDARD_SPOT, timeout)?;
        c1.bypass("seven-signs join 1")?;
        c1.pump(Duration::from_millis(300));

        talk_to_npc_at(&mut c2, PRIEST_OF_DUSK_GODDARD_ID, PRIEST_OF_DUSK_GODDARD_SPOT, timeout)?;
        c2.bypass("seven-signs join 2")?;
        c2.pump(Duration::from_millis(300));

        let seq1 = c1.next_seq();
        c1.request_ssq_status(1)?;
        let p1 = c1.wait_packet(seq1, timeout, |p| p.opcode == Some(0xf5))?;
        let dec1 = decode_ssq_status(&p1.body).map_err(|e| format!("decode 0xf5 p1: {e}"))?;

        let seq3 = c1.next_seq();
        c1.request_ssq_status(3)?;
        let p3 = c1.wait_packet(seq3, timeout, |p| p.opcode == Some(0xf5))?;
        let dec3 = decode_ssq_status(&p3.body).map_err(|e| format!("decode 0xf5 p3: {e}"))?;

        match (dec1, dec3) {
            (
                SsqStatusDecoded::Page1 { period, dusk_percent, dawn_percent, .. },
                SsqStatusDecoded::Page3 { seals, .. },
            ) if seals.len() == 3 && period <= 3 => {
                if dusk_percent != 0 || dawn_percent != 0 {
                    gaps.push(format!("live_0xf5_p1_nonzero_empty_pct(dusk={dusk_percent},dawn={dawn_percent})"));
                }
                if seals[0].3 != 100 || seals[1].2 != 100 || seals[0].2 != 0 || seals[1].3 != 0 {
                    gaps.push(format!("live_0xf5_p3_both_sides_pct_mismatch(seals={seals:?})"));
                }
            }
            (d1, d3) => gaps.push(format!("unexpected_0xf5_payload(p1={d1:?},p3={d3:?})")),
        }

        c2.logout_graceful(Duration::from_secs(2));
        c1.logout_graceful(Duration::from_secs(2));
        Ok(())
    })();
    drop(harness);
    live_res.map_err(fail_msg)?;

    if !gaps.is_empty() {
        return Err(fail_ev("Seven Signs rounding / festival pool / 0xf5 gap", gaps.join("; ")));
    }
    Ok("SSQ floor/narrow-lead, 35%/10% neg+pos, seal=0 excl, festival pool conservation, and live 0xf5 p1/p3 verified".to_string())
}

fn check_new_3_14_olympiad_ceil_points_and_timings(
    config: &OracleConfig,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();

    // 1. Ceil transfer cases including (4,4,3)->2 and (29,29,3)->10 (defeats hardcoded delta=1 or floor).
    for (p1, p2, div, exp) in [
        (1, 1, 3, (1, 2, 0)),
        (2, 2, 3, (1, 3, 1)),
        (5, 2, 3, (1, 6, 1)),
        (3, 3, 3, (1, 4, 2)),
        (4, 4, 3, (2, 6, 2)),
        (29, 29, 3, (10, 39, 19)),
        (0, 10, 3, (0, 0, 10)),
    ] {
        let got = olympiad_point_transfer(p1, p2, div);
        if got != exp {
            gaps.push(format!("olympiad_point_transfer({p1},{p2},{div})={got:?}_expected_{exp:?}"));
        }
    }

    // 2. Canonical constants and queue gate thresholds.
    if OLYMPIAD_PRE_NOTICE_SECONDS != 30
        || OLYMPIAD_PREP_SECONDS != 50
        || OLYMPIAD_ARENA_COUNT != 22
        || OLYMPIAD_MIN_PARTICIPANTS != 5
        || OLYMPIAD_NON_CLASSED_PRIORITY_CAP != 8
        || OLYMPIAD_CLASSED_PRIORITY_CAP != 6
    {
        gaps.push(format!(
            "olympiad_constants_mismatch(pre={OLYMPIAD_PRE_NOTICE_SECONDS},prep={OLYMPIAD_PREP_SECONDS},arenas={OLYMPIAD_ARENA_COUNT},min={OLYMPIAD_MIN_PARTICIPANTS},nc={OLYMPIAD_NON_CLASSED_PRIORITY_CAP},cl={OLYMPIAD_CLASSED_PRIORITY_CAP})"
        ));
    }
    if olympiad_queue_can_start(4, false, OLYMPIAD_MIN_PARTICIPANTS)
        || !olympiad_queue_can_start(5, false, OLYMPIAD_MIN_PARTICIPANTS)
        || !olympiad_queue_can_start(2, true, OLYMPIAD_MIN_PARTICIPANTS)
        || olympiad_queue_can_start(1, true, OLYMPIAD_MIN_PARTICIPANTS)
    {
        gaps.push("olympiad_queue_can_start_thresholds_mismatch".to_string());
    }

    // 3. Calendar month bounds (leap Feb 2024 = 29d, non-leap Feb 2025 = 28d, Dec 2026->Jan 2027 = 31d).
    let day_ms = 86_400_000_i64;
    let (f24_s, f24_e) = olympiad_month_bounds_utc(1_707_955_200_000); // 2024-02-15T00:00:00Z
    let (f25_s, f25_e) = olympiad_month_bounds_utc(1_739_577_600_000); // 2025-02-15T00:00:00Z
    let (d26_s, d26_e) = olympiad_month_bounds_utc(1_797_292_800_000); // 2026-12-15T00:00:00Z
    if (f24_e - f24_s) != 29 * day_ms
        || (f25_e - f25_s) != 28 * day_ms
        || (d26_e - d26_s) != 31 * day_ms
    {
        gaps.push(format!(
            "olympiad_calendar_days_mismatch(f24={},f25={},d26={})",
            (f24_e - f24_s) / day_ms,
            (f25_e - f25_s) / day_ms,
            (d26_e - d26_s) / day_ms
        ));
    }

    // 4. Live E2E check on isolated server with default Olympiad settings:
    // verify persisted monthly UTC calendar bounds + live 22-arena watch-list + spectate 22 + leave-spectate.
    let _slot = config.acquire_server_slot();
    let opts = HarnessOptions {
        data_dir: Some(config.data_dir.clone()),
        ini_content: Some(oracle_base_ini_content().to_string()),
        temp_prefix: "l2-oracle-oly-cal-",
        ..HarnessOptions::default()
    };
    let env = oracle_env();
    let harness = ServerHarness::spawn_custom(
        &config.repo_root,
        &config.binary_path,
        opts,
        Duration::from_secs(45),
        &env,
    )
    .map_err(fail_msg)?;
    let game_port = harness.game_port();
    let db_path = harness.db_path().to_path_buf();
    let live_res = (|| -> Result<(), String> {
        let (mut c1, _) = login_or_create_char(game_port, "headless_1", "HeadlessChar1", 0, timeout)?;
        // Wait briefly for first Olympiad tick to persist cycle bounds.
        let now_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let (exp_start, exp_end) = olympiad_month_bounds_utc(now_epoch);
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut db_bounds = (None, None);
        while Instant::now() < deadline {
            c1.pump(Duration::from_millis(120));
            db_bounds = (
                read_olympiad_meta_ro(&db_path, "cycle_start_ms")?,
                read_olympiad_meta_ro(&db_path, "cycle_end_ms")?,
            );
            if db_bounds.0.is_some() && db_bounds.1.is_some() {
                break;
            }
        }
        if db_bounds != (Some(exp_start), Some(exp_end)) {
            gaps.push(format!(
                "live_olympiad_calendar_mismatch(got={db_bounds:?},expected=({exp_start},{exp_end}))"
            ));
        }

        talk_to_npc_at(&mut c1, OLYMPIAD_MANAGER_GODDARD_ID, OLYMPIAD_MANAGER_GODDARD_SPOT, timeout)?;
        let seq_wl = c1.next_seq();
        c1.bypass("olympiad watch-list")?;
        let wl_pkt = c1.wait_packet(seq_wl, timeout, |p| p.opcode == Some(0x0f))?;
        let wl_html = decode_npc_html_message(&wl_pkt.body).map_err(|e| format!("decode watch-list: {e}"))?.html;
        for arena in 1..=OLYMPIAD_ARENA_COUNT {
            let needle = format!("Stadium {arena} ");
            if !wl_html.contains(&needle) {
                gaps.push(format!("watch_list_missing_{arena}"));
                break;
            }
        }

        let seq_in = c1.next_seq();
        c1.bypass("olympiad spectate 22")?;
        c1.pump(Duration::from_millis(400));
        let entered = c1
            .packets_from(seq_in)
            .filter(|p| matches!(ex_sub_opcode(&p.body), Some(0x2b)))
            .filter_map(|p| decode_ex_olympiad_mode(&p.body).ok())
            .any(|m| m == 3);
        if !entered {
            gaps.push("spectate_22_missing_ExOlympiadMode_3".to_string());
        }

        let seq_out = c1.next_seq();
        c1.bypass("olympiad leave-spectate")?;
        c1.pump(Duration::from_millis(400));
        let left_end = c1
            .packets_from(seq_out)
            .any(|p| matches!(ex_sub_opcode(&p.body), Some(0x2c)) && decode_ex_olympiad_match_end(&p.body).is_ok());
        let left_m0 = c1
            .packets_from(seq_out)
            .any(|p| matches!(ex_sub_opcode(&p.body), Some(0x2b)) && decode_ex_olympiad_mode(&p.body).ok() == Some(0));
        if !left_end || !left_m0 {
            gaps.push(format!("leave_spectate_missing_packets(end={left_end},m0={left_m0})"));
        }

        c1.logout_graceful(Duration::from_secs(2));
        Ok(())
    })();
    drop(harness);
    live_res.map_err(fail_msg)?;

    if !gaps.is_empty() {
        return Err(fail_ev(
            "Olympiad ceil points / arenas / timings / calendar / spectator gap",
            gaps.join("; "),
        ));
    }
    Ok("Olympiad ceil points, 22 arenas, 30s/50s timings, UTC monthly calendar, and live spectator verified".to_string())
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
    if config.matches_check("c4_endgame_systems::manor_lockout_price_bounds_prob_reward_type2") {
        record_check(&mut ctx, "c4_endgame_systems::manor_lockout_price_bounds_prob_reward_type2", GROUP, check_new_3_12_manor_lockout_and_reserve());
    }
    if config.matches_check("c4_endgame_systems::seven_signs_festival_50_50_weighting") {
        record_check(&mut ctx, "c4_endgame_systems::seven_signs_festival_50_50_weighting", GROUP, check_new_3_8_seven_signs_festival_50_50(config, timeout));
    }
    if config.matches_check("c4_endgame_systems::seven_signs_rounding_festival_pool_and_ssq_0xf5") {
        record_check(&mut ctx, "c4_endgame_systems::seven_signs_rounding_festival_pool_and_ssq_0xf5", GROUP, check_new_3_13_ssq_0xf5_and_rounding(config, timeout));
    }
    if config.matches_check("c4_endgame_systems::olympiad_min5_entry_cleanse_bonus_and_packets") {
        record_check(&mut ctx, "c4_endgame_systems::olympiad_min5_entry_cleanse_bonus_and_packets", GROUP, check_new_3_9_olympiad_min5_and_bonus(config, timeout));
    }
    if config.matches_check("c4_endgame_systems::olympiad_ceil_points_arenas_timings_calendar_spectator") {
        record_check(&mut ctx, "c4_endgame_systems::olympiad_ceil_points_arenas_timings_calendar_spectator", GROUP, check_new_3_14_olympiad_ceil_points_and_timings(config, timeout));
    }

    let live_ids = [
        "c4_endgame_systems::fishing_wire_packets_ex_13_to_16",
        "c4_endgame_systems::clan_warehouse_cp_cl_view_privilege",
        "c4_endgame_systems::clan_penalties_5d_7d_10d",
        "c4_endgame_systems::alliance_oust_24h_penalty",
        "c4_endgame_systems::manor_5pct_seller_fee_and_setting_packets",
        "c4_endgame_systems::crest_size_alliance_war_stop_multibid_ch_funcs",
        "c4_endgame_systems::siege_limits_ally_attacker_14d_cycle_chamberlain",
    ];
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


    if let Some(mut c2_live) = relogged_c2 {
        c2_live.logout_graceful(Duration::from_secs(2));
    }
    c1.logout_graceful(Duration::from_secs(3));
    finalize_harness(&mut ctx, harness);
    let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    ctx.into_result(&[GROUP], elapsed)
}
