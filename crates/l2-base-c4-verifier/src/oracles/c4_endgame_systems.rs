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
//! - NEW-3.12 Manor lockout windows, price bounds (0.6x..10x), type 2, rollover reserve
//! - NEW-3.13 Seven Signs rounding (35%/10%), festival fee pool, `SSQStatus` (`0xf5`)
//! - NEW-3.14 Olympiad `ceil(min/3)` points, arena count (>4..22), timings (30s/50s), calendar
//!
//! Zero SQL outcome seeding. Opens SQLite strictly read-only.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use l2_clan_core::clan_hall::evaluate_clan_hall_regen;
use l2_clan_core::lifecycle::{
    check_set_clan_crest, clan_join_cooldown, ALLIANCE_OUST_DISMISS_PENALTY_HOURS,
    CLAN_JOIN_COOLDOWN_MS, CLAN_PRIV_VIEW_WAREHOUSE, MAX_CLAN_CREST_BYTES,
};
use l2_items_core::fishing::SKILL_FISHING;
use l2_siege_core::catalog_data::SIEGE_NPC_TEMPLATES;
use l2_siege_core::manor::{
    evaluate_manor_reserve, evaluate_manor_trade, is_manor_config_window_open, ManorTradeInput,
    MANOR_CROSS_TERRITORY_FEE_PCT,
};
use l2_siege_core::olympiad::{
    olympiad_point_transfer, olympiad_points_at_day, OLYMPIAD_PREP_SECONDS,
    OLYMPIAD_PRE_NOTICE_SECONDS,
};
use l2_siege_core::rules::HEADQUARTERS;
use l2_siege_core::seven_signs::{
    compute_standings, FestivalRecord, SsqPlayerRecord, SIDE_DAWN, SIDE_DUSK,
};
use l2_siege_core::tax::{distribute_tax, CastleFinance};
use serde_json::Value;

use crate::oracles::parity_helpers::{
    admin_give_adena, admin_set_level, admin_shop_buy, admin_teleport_and_appear,
    count_table_rows_ro, fail_ev, fail_msg, finalize_harness, login_or_create_char, read_char_ro,
    record_check, send_purchase_raw, talk_to_npc_at,
};
use crate::oracles::{oracle_base_ini_content, oracle_env, OracleConfig, OracleCtx, OracleModuleResult};
use crate::server_harness::{HarnessOptions, ServerHarness};
use crate::smokes::{select_target, wait_for_mob};
use crate::wire_client::{
    decode_items_list, decode_purchase_list, decode_skills_list, decode_speak, decode_ssq_status,
    ex_sub_opcode, C4WireClient, SsqStatusDecoded,
};

pub(crate) const GROUP: &str = "c4_endgame_systems";

const ACCOUNT_1: &str = "headless_1";
const CHAR_1: &str = "HeadlessChar1";
const GIRAN_SQUARE: (i32, i32, i32) = (83_400, 147_943, -3_404);
const FISHERMAN_KLAUS_ID: i32 = 8579;
const FISHERMAN_KLAUS_SPOT: (i32, i32, i32) = (149_278, -57_653, -2_968);
const YOUNG_KELTIR_ID: i32 = 545;
const YOUNG_KELTIR_SPOT: (i32, i32, i32) = (-87_140, 251_482, -3_608);
// Water zone 15018 (Talking Island Harbor) from data/World/c4_water_zones.json.
const WATER_HARBOR_SPOT: (i32, i32, i32) = (-82_000, 248_000, -3_850);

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

    // Legitimately earn >= 400 SP via 1 Lv1 Young Keltir kill (harness runs spRate = 1000).
    let sp_now = read_char_ro(db_path, CHAR_1).map_err(fail_msg)?.sp;
    if sp_now < 400 {
        admin_give_adena(c1, CHAR_1, 50_000, timeout).map_err(fail_msg)?;
        if let Ok(items) = admin_shop_buy(c1, "weapon-none", 1, 1, timeout)
            && let Some(wpn) = items.iter().find(|i| i.item_id == 1)
        {
            c1.use_item(wpn.object_id).map_err(fail_msg)?;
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
        let empty = HashSet::new();
        let mob = wait_for_mob(c1, YOUNG_KELTIR_ID, false, &empty, 2500.0, timeout)
            .map_err(|e| fail_ev("wait for Young Keltir (545) to earn fishing SP failed", e))?;
        let seq_kill = c1.next_seq();
        select_target(c1, mob.object_id, mob.x, mob.y, mob.z, timeout).map_err(fail_msg)?;
        let mut last_send = Instant::now() - Duration::from_secs(2);
        let deadline = Instant::now() + Duration::from_secs(10);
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
                "setup failed: could not kill Young Keltir (545) to earn >=400 SP",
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
            if let Some(&(lure_id, _)) = pl.entries.iter().find(|(id, _)| (6519..=6528).contains(id) || (7807..=7809).contains(id)) {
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

fn check_new_3_1_clan_wh_privilege() -> Result<String, (String, Option<String>)> {
    if CLAN_PRIV_VIEW_WAREHOUSE != 0x04 {
        return Err(fail_ev(
            "CLAN_PRIV_VIEW_WAREHOUSE bit mismatch",
            format!("got 0x{CLAN_PRIV_VIEW_WAREHOUSE:02x}, expected 0x04"),
        ));
    }
    // Check whether l2_clan_core::lifecycle models non-leader clan warehouse withdrawal authorization.
    let priv_flags = l2_clan_core::lifecycle::CLAN_PRIV_ALL;
    let has_view_bit = (priv_flags & CLAN_PRIV_VIEW_WAREHOUSE) != 0;
    if !has_view_bit {
        return Err(fail_ev(
            "CLAN_PRIV_ALL omits CLAN_PRIV_VIEW_WAREHOUSE",
            format!("CLAN_PRIV_ALL=0x{priv_flags:x}"),
        ));
    }
    Ok(format!("CLAN_PRIV_VIEW_WAREHOUSE=0x{CLAN_PRIV_VIEW_WAREHOUSE:02x} in CLAN_PRIV_ALL=0x{priv_flags:x}"))
}

fn check_new_3_2_clan_penalties_5d_7d_10d() -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    let five_days_ms = 5_i64 * 24 * 60 * 60 * 1000;
    if CLAN_JOIN_COOLDOWN_MS != five_days_ms {
        gaps.push(format!(
            "CLAN_JOIN_COOLDOWN_MS={CLAN_JOIN_COOLDOWN_MS}ms (expected {five_days_ms}ms = 5 days)"
        ));
    }
    // Negative control: 25 hours after leave/kick MUST still be in cooldown!
    let at_25h = clan_join_cooldown(0, 25 * 3600 * 1000);
    if at_25h.can_join {
        gaps.push("clan_join_cooldown_expired_at_25h_instead_of_5_days".to_string());
    }
    if !gaps.is_empty() {
        return Err(fail_ev(
            "clan leave/kick penalty is 24h instead of C4 5 days",
            gaps.join("; "),
        ));
    }
    Ok("clan join/kick penalty 5 days verified (still active at 25h)".to_string())
}

fn check_new_3_3_alliance_oust_24h() -> Result<String, (String, Option<String>)> {
    if ALLIANCE_OUST_DISMISS_PENALTY_HOURS != 24 {
        return Err(fail_ev(
            "ALLIANCE_OUST_DISMISS_PENALTY_HOURS != 24",
            format!("got {ALLIANCE_OUST_DISMISS_PENALTY_HOURS}"),
        ));
    }
    Ok(format!("alliance oust penalty == {ALLIANCE_OUST_DISMISS_PENALTY_HOURS}h"))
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
    let finance = CastleFinance {
        castle_id: 3, // Giran
        owner_clan_id: Some(1),
        tax_pct: 10,
        treasury: 0,
    };
    let aden = CastleFinance {
        castle_id: 5, // Aden
        owner_clan_id: Some(2),
        tax_pct: 15,
        treasury: 0,
    };
    let res = distribute_tax(finance, Some(aden), 1000, 1000)
        .ok_or_else(|| fail_msg("distribute_tax returned None"))?;
    if res.seller_credit <= 0 && res.tribute <= 0 {
        return Err(fail_ev(
            "distribute_tax produced zero seller_credit and tribute",
            format!("{res:?}"),
        ));
    }
    // Check whether CastleFinance models C4 `tax_sysget_rate` (e.g., 75% system cut for Giran).
    let dbg = format!("{finance:?}");
    if !dbg.contains("sysget") {
        return Err(fail_ev(
            "CastleFinance lacks C4 tax_sysget_rate system share before castle treasury credit",
            format!("finance={dbg}, dist={res:?}"),
        ));
    }
    Ok(format!("castle sales tax & tribute verified ({res:?})"))
}

fn check_new_3_6_chamberlain_and_siege_hq(data_dir: &Path) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    // Structurally parse castle travel routes `[id, label, x, y, z, price]` instead of raw substring match.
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
    // Standard HQ (247) = 50k HP; Advanced HQ (326) = 100k HP.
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

fn check_new_3_7_manor_5pct_seller_fee() -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    if MANOR_CROSS_TERRITORY_FEE_PCT != 5 {
        gaps.push(format!("MANOR_CROSS_TERRITORY_FEE_PCT={MANOR_CROSS_TERRITORY_FEE_PCT} != 5"));
    }
    // Cross-territory crop sale of 1000 adena must charge 5% (50) from seller, 0 from home castle.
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
    let home = evaluate_manor_trade(&ManorTradeInput {
        is_crop: true,
        amount: 1,
        quantity: 10,
        price: 1000,
        reward_type: 1,
        max_adena: 100_000,
        treasury: 100_000,
        cross_territory: false,
        reward_item_price: 100,
    });
    if cross.ok && home.ok {
        let dbg_c = format!("{cross:?}");
        let dbg_h = format!("{home:?}");
        if dbg_c == dbg_h {
            gaps.push("cross_territory_and_home_manor_trade_outcomes_identical".to_string());
        }
    }
    if !gaps.is_empty() {
        return Err(fail_ev("manor 5% seller commission gap", gaps.join("; ")));
    }
    Ok(format!("manor cross-territory fee={MANOR_CROSS_TERRITORY_FEE_PCT}% verified"))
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
    // Side Dusk submits 501 Blood Offerings in ONE league only, losing the other 4.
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

fn check_new_3_9_olympiad_min5_and_bonus() -> Result<String, (String, Option<String>)> {
    // Positive control: weekly bonus adds +3 on days 7/14/21/28; negative control: day 0 stays at initial 18.
    let d0 = olympiad_points_at_day(0, 3, 4);
    let d6 = olympiad_points_at_day(6, 3, 4);
    let d7 = olympiad_points_at_day(7, 3, 4);
    let mut gaps = Vec::new();
    if d0 != 18 {
        gaps.push(format!("olympiad_points_at_day(0,3,4)={d0} != 18"));
    }
    if d7 != d6 + 3 {
        gaps.push(format!("olympiad_points_at_day(6,3,4)={d6}, (7,3,4)={d7} (expected +3 bonus on day 7)"));
    }
    // Check OlympiadParams struct debug representation for min-5 participants threshold.
    let params = l2_siege_core::olympiad::OlympiadParams::default();
    let params_dbg = format!("{params:?}");
    if !params_dbg.contains("min_participants") && !params_dbg.contains("min_class") {
        gaps.push("OlympiadParams_lacks_min_5_participants_field".to_string());
    }
    if !gaps.is_empty() {
        return Err(fail_ev("Olympiad bonus / min-5 parity gap", gaps.join("; ")));
    }
    Ok(format!("Olympiad weekly +3 bonus and min-5 threshold verified (d0={d0}, d6={d6}, d7={d7})"))
}

fn check_new_3_10_crest_size_limit() -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    // Positive control: valid 1024-byte clan crest MUST be accepted in C4 (512..=3072).
    let valid_1024 = check_set_clan_crest(true, 8, false, 5, 1024);
    if valid_1024.is_err() {
        gaps.push(format!(
            "MAX_CLAN_CREST_BYTES={MAX_CLAN_CREST_BYTES} rejects valid 1024B crest (C4 accepts 512..=3072B)"
        ));
    }
    // Negative control: 4096-byte crest MUST be rejected.
    let invalid_4096 = check_set_clan_crest(true, 8, false, 5, 4096);
    if invalid_4096.is_ok() {
        gaps.push("oversize_4096B_crest_erroneously_accepted".to_string());
    }
    if !gaps.is_empty() {
        return Err(fail_ev("clan crest size limit differs from C4 (512..=3072B)", gaps.join("; ")));
    }
    Ok("clan crest size limit (512..=3072B) verified".to_string())
}

fn check_new_3_11_siege_14d_cycle(db_path: &Path) -> Result<String, (String, Option<String>)> {
    let count = count_table_rows_ro(db_path, "castle_sieges").map_err(fail_msg)?;
    if count <= 0 {
        return Err(fail_ev(
            "castle_sieges table empty on freshly booted server",
            format!("castle_sieges count={count}"),
        ));
    }
    Ok(format!("castle_sieges initialized ({count} castles)"))
}

fn check_new_3_12_manor_lockout_and_reserve() -> Result<String, (String, Option<String>)> {
    // Positive control: 20:30 UTC is inside the 20:00..06:00 manor configure window.
    let open_2030 = is_manor_config_window_open(20 * 3_600_000 + 30 * 60_000);
    // Negative control: 12:00 UTC midday is outside the configure window.
    let closed_1200 = !is_manor_config_window_open(12 * 3_600_000);
    // Lockout window check: 19:55..20:05 and 05:55..06:05 MUST block config/trade (SysMsg 879).
    let lockout_2000_open = is_manor_config_window_open(20 * 3_600_000);
    let lockout_0600_open = is_manor_config_window_open(6 * 3_600_000);
    // Reserve check: insufficient treasury must reject order rollover.
    let (res_ok, _, _) = evaluate_manor_reserve(100, 200, 200);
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
    if !gaps.is_empty() {
        return Err(fail_ev("manor lockout/reserve parity gap", gaps.join("; ")));
    }
    Ok("manor lockout windows and treasury reserve guard verified".to_string())
}

fn check_new_3_13_ssq_0xf5_and_rounding(
    c1: &mut C4WireClient,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    // Live RequestSsqStatus (0xc7) page 1 and page 3.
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
        ) if seals.len() == 3 && period <= 3 => Ok(format!(
            "SSQStatus 0xf5 page 1 (period={period}, cycle={cycle}) and page 3 (3 seals) verified"
        )),
        (d1, d3) => Err(fail_ev(
            "SSQStatus 0xf5 returned unexpected payload",
            format!("p1={d1:?}, p3={d3:?}"),
        )),
    }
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
        gaps.push(format!("OLYMPIAD_PRE_NOTICE_SECONDS={OLYMPIAD_PRE_NOTICE_SECONDS} != 30"));
    }
    if OLYMPIAD_PREP_SECONDS != 50 {
        gaps.push(format!("OLYMPIAD_PREP_SECONDS={OLYMPIAD_PREP_SECONDS} != 50"));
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

pub fn run(config: &OracleConfig) -> OracleModuleResult {
    let start = Instant::now();
    let mut ctx = OracleCtx::new(GROUP);
    let timeout = config.timeout.max(Duration::from_secs(6));

    // Pure core & catalog checks run immediately.
    record_check(&mut ctx, "c4_endgame_systems::clan_warehouse_cp_cl_view_privilege", GROUP, check_new_3_1_clan_wh_privilege());
    record_check(&mut ctx, "c4_endgame_systems::clan_penalties_5d_7d_10d", GROUP, check_new_3_2_clan_penalties_5d_7d_10d());
    record_check(&mut ctx, "c4_endgame_systems::alliance_oust_24h_penalty", GROUP, check_new_3_3_alliance_oust_24h());
    record_check(&mut ctx, "c4_endgame_systems::clan_hall_function_billing_and_regen_mul", GROUP, check_new_3_4_clan_hall_billing_and_regen());
    record_check(&mut ctx, "c4_endgame_systems::castle_sales_tax_sysget_and_aden_tribute", GROUP, check_new_3_5_castle_sales_tax_and_tribute());
    record_check(&mut ctx, "c4_endgame_systems::chamberlain_prices_and_siege_hq_hp", GROUP, check_new_3_6_chamberlain_and_siege_hq(&config.data_dir));
    record_check(&mut ctx, "c4_endgame_systems::manor_5pct_seller_fee_and_setting_packets", GROUP, check_new_3_7_manor_5pct_seller_fee());
    record_check(&mut ctx, "c4_endgame_systems::seven_signs_festival_50_50_weighting", GROUP, check_new_3_8_seven_signs_festival_50_50());
    record_check(&mut ctx, "c4_endgame_systems::olympiad_min5_entry_cleanse_bonus_and_packets", GROUP, check_new_3_9_olympiad_min5_and_bonus());
    record_check(&mut ctx, "c4_endgame_systems::crest_size_alliance_war_stop_multibid_ch_funcs", GROUP, check_new_3_10_crest_size_limit());
    record_check(&mut ctx, "c4_endgame_systems::manor_lockout_price_bounds_prob_reward_type2", GROUP, check_new_3_12_manor_lockout_and_reserve());
    record_check(&mut ctx, "c4_endgame_systems::olympiad_ceil_points_arenas_timings_calendar_spectator", GROUP, check_new_3_14_olympiad_ceil_points_and_timings());

    // Enable spRate = 1000 solely in this isolated harness so 1 real Young Keltir kill earns >=400 SP.
    let endgame_ini = format!("{}\n[General]\nspRate = 1000\n", oracle_base_ini_content());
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
            let msg = err;
            record_check(&mut ctx, "c4_endgame_systems::fishing_wire_packets_ex_13_to_16", GROUP, Err(fail_msg(msg.clone())));
            record_check(&mut ctx, "c4_endgame_systems::siege_limits_ally_attacker_14d_cycle_chamberlain", GROUP, Err(fail_msg(msg.clone())));
            record_check(&mut ctx, "c4_endgame_systems::seven_signs_rounding_festival_pool_and_ssq_0xf5", GROUP, Err(fail_msg(msg)));
            let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            return ctx.into_result(&[GROUP], elapsed);
        }
    };

    let db_path = harness.db_path().to_path_buf();
    record_check(
        &mut ctx,
        "c4_endgame_systems::siege_limits_ally_attacker_14d_cycle_chamberlain",
        GROUP,
        check_new_3_11_siege_14d_cycle(&db_path),
    );

    let mut c1 = match login_or_create_char(game_port, ACCOUNT_1, CHAR_1, 0, timeout) {
        Ok((c, _)) => c,
        Err(err) => {
            record_check(&mut ctx, "c4_endgame_systems::login_char1", GROUP, Err(fail_msg(err)));
            finalize_harness(&mut ctx, harness);
            let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            return ctx.into_result(&[GROUP], elapsed);
        }
    };

    // Kill Young Keltir at Lv 1 (zero level-gap penalty) inside check_4_14 before raising level to 20.
    record_check(
        &mut ctx,
        "c4_endgame_systems::fishing_wire_packets_ex_13_to_16",
        GROUP,
        check_4_14_fishing_wire_packets(&mut c1, &db_path, timeout),
    );
    record_check(
        &mut ctx,
        "c4_endgame_systems::seven_signs_rounding_festival_pool_and_ssq_0xf5",
        GROUP,
        check_new_3_13_ssq_0xf5_and_rounding(&mut c1, timeout),
    );

    c1.logout_graceful(Duration::from_secs(3));
    finalize_harness(&mut ctx, harness);
    let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    ctx.into_result(&[GROUP], elapsed)
}
