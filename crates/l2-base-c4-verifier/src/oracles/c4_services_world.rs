//! C4 behavioral parity oracle module: `c4_services_world` (15 checks).
//!
//! Covers:
//! - 4.1  Karma gating on regular merchant, warehouse keeper, and gatekeeper NPCs
//! - 4.2  MultiSell list-id independence, castle tax formula, keep_enchanted, insufficient adena
//! - 4.3  Active quest cap of 16 + slot release via QuestAbort
//! - 4.4  Quest registry completeness (all 9 families, playability audit, 600-699 series) + live controls
//! - 4.12 Consumable skill mapping integrity (healing/haste potions, mana drugs)
//! - 4.13 Spellbook requirement on skill acquisition + core C4 skill catalog (`1323`, etc.)
//! - 4.16 Clan Hall door wire packets (`0x4c`/`0x4d`) + non-castle door catalog completeness
//! - 4.17 Environmental zones (`damage`/`poison`/`swamp`/`mother_tree`) + combat arenas
//! - D6   Live E2E quest playthroughs (Q261 repeatable Adena/EXP + Q158 one-time item/lockout)
//! - D9   Chat channels, friend list, block list, recommend, social emotes, walk/run toggle
//!
//! Zero SQL outcome seeding. Opens SQLite strictly read-only.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use l2_world_data::zones::is_in_giran_arena;
use serde_json::Value;

use crate::oracles::parity_helpers::{
    admin_full_buff, admin_give_adena, admin_set_level, admin_shop_buy, admin_teleport_and_appear,
    ATTR_CUR_MP, fail_ev, fail_msg, finalize_harness, latest_hp_mp_for, latest_user_info_for,
    login_or_create_char, read_char_adena_ro, read_char_ro, record_check, send_purchase_raw,
    spawn_parity_harness, talk_to_npc_at,
};
use crate::oracles::{OracleConfig, OracleCtx, OracleModuleResult};
use crate::smokes::{dist_2d, select_target, wait_for_mob};
use crate::wire_client::{
    decode_abnormal_status_entries, decode_char_info, decode_door_info,
    decode_door_status_update, decode_etc_status_update, decode_friend_list,
    decode_friend_recv_request, decode_items_list, decode_magic_skill_use,
    decode_multi_sell_list, decode_npc_html_message, decode_purchase_list, decode_quest_list,
    decode_skills_list, decode_social_action, decode_speak, decode_status_update, decode_stop_move_loc,
    decode_system_message, decode_user_info, decode_walk_and_run, C4WireClient, SysMsgParam,
};

pub(crate) const GROUP: &str = "c4_services_world";

const ACCOUNT_1: &str = "headless_1";
const CHAR_1: &str = "HeadlessChar1";
const ACCOUNT_2: &str = "headless_2";
const CHAR_2: &str = "HeadlessChar2";
const ACCOUNT_3: &str = "headless_3";
const CHAR_3: &str = "HeadlessChar3";
const ACCOUNT_4: &str = "headless_4";
const CHAR_4: &str = "HeadlessChar4";
const ACCOUNT_5: &str = "headless_5";
const CHAR_5: &str = "HeadlessChar5";
const ACCOUNT_6: &str = "headless_6";
const CHAR_6: &str = "HeadlessChar6";
const ELVEN_FIGHTER_CLASS_ID: i32 = 18;

const MERCHANT_HELVETIA_ID: i32 = 7081;
const MERCHANT_HELVETIA_SPOT: (i32, i32, i32) = (80_518, 147_922, -3_506);
const WAREHOUSE_WILFORD_ID: i32 = 7005;
const WAREHOUSE_WILFORD_SPOT: (i32, i32, i32) = (-81_512, 243_424, -3_720);
const GATEKEEPER_CLARISSA_ID: i32 = 7080;
const GATEKEEPER_CLARISSA_SPOT: (i32, i32, i32) = (83_396, 147_904, -3_404);
const GALLADUCCI_ID: i32 = 7097;
const GALLADUCCI_SPOT: (i32, i32, i32) = (79_599, 145_522, -3_494);
const ALEXANDRIA_ID: i32 = 7098;
const ALEXANDRIA_SPOT: (i32, i32, i32) = (79_599, 145_457, -3_494);
const PUSHKIN_ID: i32 = 7300;
const PUSHKIN_SPOT: (i32, i32, i32) = (77_458, 148_169, -3_595);
const PANO_ID: i32 = 7078;
const PANO_SPOT: (i32, i32, i32) = (16_970, 170_391, -3_496);
const CRYSTAL_D_ID: i32 = 1458;
const CRYSTAL_C_ID: i32 = 1459;
const BLACKSMITH_D_EXCHANGE_LIST_ID: i32 = 1001;
const FISHERMAN_KLAUS_ID: i32 = 8579;
const FISHERMAN_KLAUS_SPOT: (i32, i32, i32) = (149_278, -57_653, -2_968);
const OPEN_FIELD_SPOT: (i32, i32, i32) = (80_000, 140_000, -3_500);
const GIRAN_CH_DOOR_ID: i32 = 22_220_012;
const GIRAN_CH_HALL_ID: i32 = 44;
const GIRAN_CH_DOOR_SPOT: (i32, i32, i32) = (83_618, 145_382, -3_360);
const SWAMP_SPOT: (i32, i32, i32) = (17_144, 114_152, -3_420);
const DAMAGE_ZONE_SPOT: (i32, i32, i32) = (178_000, -115_000, -3_700);
const MOTHER_TREE_SPOT: (i32, i32, i32) = (46_934, 51_467, -2_977);

const GREATER_HEALING_POTION_ID: i32 = 1539;
const HEALING_POTION_ID: i32 = 1061;
const HASTE_POTION_ID: i32 = 734;
const MANA_DRUG_ID: i32 = 726;
const MANA_POTION_ID: i32 = 728;

// 17 distinct Human-eligible quests (race=None, min_level <= 28, no prerequisite item) with real NPC spawns.
const QUEST_FIXTURES: &[(i32, i32, (i32, i32, i32))] = &[
    (257, 7039, (-82_236, 241_573, -3_728)),
    (347, 7526, (115_315, -182_155, -1_444)),
    (325, 7336, (-14_005, 126_542, -3_148)),
    (259, 7497, (-114_685, 222_291, -2_925)),
    (362, 7957, (18_378, 145_052, -3_074)),
    (306, 7004, (-84_204, 240_403, -3_717)),
    (317, 7361, (45_610, 49_008, -3_059)),
    (379, 7074, (16_937, 144_041, -3_014)),
    (326, 7435, (-79_705, 155_131, -3_176)),
    (328, 7436, (-16_832, 210_256, -3_661)),
    (380, 7069, (16_236, 142_153, -2_688)),
    (298, 7333, (-16_623, 124_028, -3_118)),
    (369, 7376, (-79_557, 150_982, -3_043)),
    (370, 7612, (-16_895, 194_229, -4_207)),
    (330, 7469, (21_040, 144_608, -3_069)),
    (363, 7956, (17_025, 146_070, -3_074)),
    // Q340 (Subjugation of Lizardmen) starts at Guard Weisz (7385) in Gludin Village.
    (340, 7385, (-77_291, 155_983, -3_191)),
];

const ARENA_SPOTS: &[(&str, (i32, i32, i32), (i32, i32, i32))] = &[
    ("giran_arena", (73_000, 142_760, -3_768), (73_890, 142_656, -3_778)),
    ("gludin_arena", (-88_000, 142_000, -3_640), (-86_800, 142_500, -3_640)),
    ("monster_derby", (12_661, 183_400, -3_560), (14_500, 183_400, -3_560)),
    ("colosseum_1", (149_460, 46_725, -3_413), (146_900, 46_725, -3_413)),
];

struct SkillCatalogEntry {
    name: String,
    level_count: usize,
    buff_ms: i64,
    first_item_id: i64,
}

fn load_and_validate_skill_catalog(
    data_dir: &Path,
) -> Result<(BTreeMap<i32, SkillCatalogEntry>, Vec<String>), String> {
    let mut catalog: BTreeMap<i32, SkillCatalogEntry> = BTreeMap::new();
    let mut schema_errors = Vec::new();
    for (rel, expected_passive, require_time) in [
        ("Skills/Active/active.json", Some(false), true),
        ("Skills/Passive/passive.json", Some(true), false),
        ("Skills/Switch/switch.json", None, false),
    ] {
        let path = data_dir.join(rel);
        if !path.is_file() {
            return Err(format!("missing skill catalog file {}", path.display()));
        }
        let raw = fs::read_to_string(&path)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        let val: Value = serde_json::from_str(&raw)
            .map_err(|e| format!("parse {}: {e}", path.display()))?;
        let Some(arr) = val.as_array() else {
            return Err(format!("{} must be a JSON array", path.display()));
        };
        for (idx, item) in arr.iter().enumerate() {
            let Some(sid) = item
                .get("selfId")
                .and_then(Value::as_i64)
                .and_then(|v| i32::try_from(v).ok())
                .filter(|&v| v > 0)
            else {
                schema_errors.push(format!("{rel}[{idx}]:invalid_or_missing_selfId"));
                continue;
            };
            if catalog.contains_key(&sid) {
                schema_errors.push(format!("{rel}[{idx}]:duplicate_skill_id_{sid}"));
                continue;
            }
            let Some(tmpl) = item.get("template").and_then(Value::as_object) else {
                schema_errors.push(format!("{rel}:skill_{sid}_missing_template"));
                continue;
            };
            let name = tmpl
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let lower = name.to_ascii_lowercase();
            // Skill 2004 is a pre-existing legacy `notDone` rule entry in skill_rules_data.rs.
            let is_legacy_not_done = sid == 2004;
            if !is_legacy_not_done
                && (lower.is_empty()
                    || matches!(lower.as_str(), "none" | "null" | "deleted" | "dummy" | "placeholder" | "unknown")
                    || lower.contains("deleted"))
            {
                schema_errors.push(format!("{rel}:skill_{sid}_placeholder_or_deleted_name:{name:?}"));
                continue;
            }
            if let Some(exp_p) = expected_passive {
                match tmpl.get("passive").and_then(Value::as_bool) {
                    Some(got) if got == exp_p => {}
                    other => {
                        schema_errors.push(format!("{rel}:skill_{sid}_passive_mismatch:{other:?}"));
                        continue;
                    }
                }
            }
            let mut buff_ms = 0i64;
            if require_time {
                match item.get("time").and_then(Value::as_object) {
                    Some(time_obj) => {
                        let ht = time_obj.get("hitTime").and_then(Value::as_i64);
                        let ru = time_obj.get("reuse").and_then(Value::as_i64);
                        let bf = time_obj.get("buff").and_then(Value::as_i64);
                        match (ht, ru, bf) {
                            (Some(h), Some(r), Some(b)) if h >= 0 && r >= 0 && b >= 0 => buff_ms = b,
                            _ => {
                                schema_errors.push(format!("{rel}:skill_{sid}_invalid_time_fields"));
                                continue;
                            }
                        }
                    }
                    None => {
                        schema_errors.push(format!("{rel}:skill_{sid}_missing_time_object"));
                        continue;
                    }
                }
            }
            let Some(levels) = item.get("levels").and_then(Value::as_array).filter(|a| !a.is_empty()) else {
                schema_errors.push(format!("{rel}:skill_{sid}_missing_or_empty_levels"));
                continue;
            };
            let mut first_item_id = 0i64;
            let mut lv_ok = true;
            for (li, lv) in levels.iter().enumerate() {
                let level_num = lv.get("level").and_then(Value::as_i64);
                let power = lv.get("power").and_then(Value::as_f64);
                let mp = lv.get("mp").and_then(Value::as_f64);
                let hp = lv.get("hp").and_then(Value::as_f64);
                let iid = lv.get("itemId").and_then(Value::as_i64);
                let icnt = lv.get("itemCount").and_then(Value::as_i64);
                match (level_num, power, mp, hp, iid, icnt) {
                    (Some(l), Some(pw), Some(m), Some(h), Some(id), Some(cnt))
                        if l >= 1 && pw.is_finite() && m.is_finite() && m >= 0.0 && h.is_finite() && h >= 0.0 && id >= 0 && cnt >= 0 =>
                    {
                        if li == 0 {
                            first_item_id = id;
                        }
                    }
                    _ => {
                        schema_errors.push(format!("{rel}:skill_{sid}_lv_{li}_invalid_fields"));
                        lv_ok = false;
                        break;
                    }
                }
            }
            if !lv_ok {
                continue;
            }
            catalog.insert(
                sid,
                SkillCatalogEntry {
                    name: name.to_string(),
                    level_count: levels.len(),
                    buff_ms,
                    first_item_id,
                },
            );
        }
    }
    Ok((catalog, schema_errors))
}

fn extract_first_gatekeeper_dest(html: &str) -> Option<String> {
    let marker = "bypass -h gatekeeper-teleport ";
    let idx = html.find(marker)?;
    let rest = &html[idx + marker.len()..];
    let end = rest.find('"')?;
    let dest = rest[..end].trim();
    (!dest.is_empty()).then(|| dest.to_string())
}

fn read_item_counts_and_enchants_ro(
    db_path: &Path,
    char_name: &str,
    self_id: i32,
) -> Result<Vec<(i64, i64, i64)>, String> {
    let conn = crate::oracles::open_db_readonly(db_path)?;
    let mut stmt = conn
        .prepare(
            "SELECT i.id, i.amount, i.enchant FROM items i \
             JOIN characters c ON c.id = i.characterId \
             WHERE c.name = ?1 AND i.selfId = ?2 AND i.amount > 0 \
             ORDER BY i.id",
        )
        .map_err(|e| format!("prepare ro item query '{char_name}'/{self_id}: {e}"))?;
    let rows = stmt
        .query_map(rusqlite::params![char_name, self_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .map_err(|e| format!("run ro item query '{char_name}'/{self_id}: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("collect ro item query '{char_name}'/{self_id}: {e}"))?;
    Ok(rows)
}

fn drain_trailing_action_failed(client: &mut C4WireClient, after_seq: u64) {
    let _ = client.wait_packet(
        after_seq.saturating_add(1),
        Duration::from_millis(350),
        |p| p.opcode == Some(0x25),
    );
}

fn enchant_item_live(
    client: &mut C4WireClient,
    scroll_obj_id: i32,
    target_obj_id: i32,
    timeout: Duration,
) -> Result<(), String> {
    let seq_arm = client.next_seq();
    client.use_item(scroll_obj_id)?;
    let _ = client
        .wait_packet(seq_arm, timeout, |p| p.opcode == Some(0x6f))
        .map_err(|e| format!("enchant scroll use did not emit ChooseInventoryItem (0x6f): {e}"))?;
    let seq_ench = client.next_seq();
    client.enchant_item(target_obj_id)?;
    let res_pkt = client
        .wait_packet(seq_ench, timeout, |p| p.opcode == Some(0x81))
        .map_err(|e| format!("enchant_item did not emit EnchantResult (0x81): {e}"))?;
    if res_pkt.body.len() < 5 {
        return Err(format!("EnchantResult (0x81) truncated: len={}", res_pkt.body.len()));
    }
    let code = i32::from_le_bytes([
        res_pkt.body[1],
        res_pkt.body[2],
        res_pkt.body[3],
        res_pkt.body[4],
    ]);
    if code != 0 {
        return Err(format!("EnchantResult expected 0 (success), got {code}"));
    }
    client.pump(Duration::from_millis(120));
    Ok(())
}

fn assert_karma_refused(
    c1: &mut C4WireClient,
    label: &str,
    bypass_cmd: &str,
    forbidden_opcode: u8,
    violations: &mut Vec<String>,
) -> Result<(), (String, Option<String>)> {
    let seq = c1.next_seq();
    c1.bypass(bypass_cmd).map_err(fail_msg)?;
    c1.pump(Duration::from_millis(350));
    let saw_forbidden = c1.packets_from(seq).any(|p| p.opcode == Some(forbidden_opcode));
    let saw_refusal_speak = c1.packets_from(seq).any(|p| {
        p.opcode == Some(0x4a)
            && decode_speak(&p.body)
                .is_ok_and(|s| s.text.to_ascii_lowercase().contains("not welcome"))
    });
    let saw_action_failed = c1.packets_from(seq).any(|p| p.opcode == Some(0x25));
    if saw_forbidden {
        violations.push(format!("{label}_emitted_0x{forbidden_opcode:02x}_for_karma_player"));
    }
    if !saw_refusal_speak || !saw_action_failed {
        violations.push(format!(
            "{label}_missing_refusal(speak={saw_refusal_speak},action_failed={saw_action_failed})"
        ));
    }
    Ok(())
}

fn kill_char_for_pk(
    killer: &mut C4WireClient,
    killer_name: &str,
    victim: &mut C4WireClient,
    victim_name: &str,
    db_path: &Path,
    spot: (i32, i32, i32),
    timeout: Duration,
) -> Result<(i32, i64), String> {
    let victim_id = victim
        .actor_id()
        .ok_or_else(|| "missing victim actor_id".to_string())?;
    admin_teleport_and_appear(killer, spot.0, spot.1, spot.2, timeout)?;
    admin_teleport_and_appear(victim, spot.0 + 30, spot.1, spot.2, timeout)?;
    select_target(killer, victim_id, spot.0 + 30, spot.1, spot.2, timeout)?;
    // Note: send attack once; server auto-attack continues swings. Re-send only if no 0x05 seen.
    let seq_atk = killer.next_seq();
    let seq_victim = victim.next_seq();
    let mut last_send = Instant::now() - Duration::from_secs(2);
    let mut last_msg: Option<String> = None;
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut killed = false;
    while Instant::now() < deadline {
        if last_send.elapsed() >= Duration::from_millis(1200) {
            killer.attack(victim_id, spot.0 + 30, spot.1, spot.2, true)?;
            last_send = Instant::now();
        }
        let _ = killer.poll_packet(Duration::from_millis(160)); // best-effort poll during combat
        let _ = victim.poll_packet(Duration::from_millis(80)); // best-effort poll during combat
        if let Some(txt) = killer
            .packets_from(seq_atk)
            .filter_map(|p| match p.opcode {
                Some(0x4a) => decode_speak(&p.body).ok().map(|s| format!("speak:{}", s.text)),
                Some(0x64) => decode_system_message(&p.body)
                    .ok()
                    .map(|m| format!("sysmsg:{}", m.message_id)),
                _ => None,
            })
            .last()
        {
            last_msg = Some(txt);
        }
        if killer.packets_from(seq_atk).chain(victim.packets_from(seq_victim)).any(|p| {
            p.opcode == Some(0x06)
                && p.body.len() >= 5
                && i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]) == victim_id
        }) {
            killed = true;
            break;
        }
    }
    if !killed {
        let v_hp = latest_hp_mp_for(victim, victim_id, 0).0;
        let v_db_karma = read_char_ro(db_path, victim_name).ok().map(|r| r.karma); // best-effort diagnostic
        let ops: Vec<String> = killer
            .packets_from(seq_atk)
            .filter_map(|p| p.opcode.map(|op| format!("0x{op:02x}")))
            .take(24)
            .collect();
        return Err(format!(
            "killer failed to kill victim within 15s (victim_hp={v_hp:?}, db_karma={v_db_karma:?}, last_msg={last_msg:?}, ops={ops:?})"
        ));
    }
    killer.pump(Duration::from_millis(250));
    let ui = killer
        .packet_log()
        .iter()
        .rev()
        .take_while(|p| p.seq >= seq_atk)
        .find_map(|p| (p.opcode == Some(0x04)).then(|| decode_user_info(&p.body).ok()).flatten())
        .ok_or_else(|| "missing killer UserInfo after PK".to_string())?;
    let row = read_char_ro(db_path, killer_name)?;
    // Revive victim back to village for subsequent checks.
    victim.restart_point(0)?;
    victim.pump(Duration::from_millis(300));
    Ok((ui.karma, row.pk))
}

fn check_4_1_karma_npc_refusal(
    c1: &mut C4WireClient,
    killer_name: &str,
    c2: &mut C4WireClient,
    victim_name: &str,
    db_path: &Path,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let initial = read_char_ro(db_path, killer_name).map_err(fail_msg)?;
    if initial.karma != 0 {
        return Err(fail_ev(
            format!("karma_npc_refusal precondition violated: {killer_name} must start with karma == 0"),
            format!("karma={}", initial.karma),
        ));
    }

    // Positive controls: karma == 0 character is served by merchant (buy+sell),
    // warehouse (deposit+withdraw), gatekeeper, fisherman (buy+sell+guild), and multisell.
    let (_, _html_m) = talk_to_npc_at(c1, MERCHANT_HELVETIA_ID, MERCHANT_HELVETIA_SPOT, timeout)
        .map_err(|e| fail_ev("positive merchant talk failed", e))?;
    let seq = c1.next_seq();
    c1.bypass("buy-shop npc").map_err(fail_msg)?;
    let p_m = c1
        .wait_packet(seq, timeout, |p| p.opcode == Some(0x11))
        .map_err(|e| fail_ev("positive merchant buy-shop did not open BuyList (0x11)", e))?;
    drain_trailing_action_failed(c1, p_m.seq);
    let seq_msell = c1.next_seq();
    c1.bypass("sell-shop").map_err(fail_msg)?;
    let p_ms = c1
        .wait_packet(seq_msell, timeout, |p| p.opcode == Some(0x10))
        .map_err(|e| fail_ev("positive merchant sell-shop did not open SellList (0x10)", e))?;
    drain_trailing_action_failed(c1, p_ms.seq);

    let (_, _html_w) = talk_to_npc_at(c1, WAREHOUSE_WILFORD_ID, WAREHOUSE_WILFORD_SPOT, timeout)
        .map_err(|e| fail_ev("positive warehouse talk failed", e))?;
    let seq = c1.next_seq();
    c1.bypass("warehouse deposit").map_err(fail_msg)?;
    let p_wd = c1
        .wait_packet(seq, timeout, |p| p.opcode == Some(0x41))
        .map_err(|e| fail_ev("positive warehouse did not open WareHouseDepositList (0x41)", e))?;
    drain_trailing_action_failed(c1, p_wd.seq);
    let seq_ww = c1.next_seq();
    c1.bypass("warehouse withdraw").map_err(fail_msg)?;
    let p_ww = c1
        .wait_packet(seq_ww, timeout, |p| p.opcode == Some(0x42))
        .map_err(|e| fail_ev("positive warehouse did not open WareHouseWithdrawalList (0x42)", e))?;
    drain_trailing_action_failed(c1, p_ww.seq);

    let (_, _html_g) = talk_to_npc_at(c1, GATEKEEPER_CLARISSA_ID, GATEKEEPER_CLARISSA_SPOT, timeout)
        .map_err(|e| fail_ev("positive gatekeeper talk failed", e))?;
    // Open Clarissa's destination submenu first, then parse the first offered destination ID.
    let seq_menu = c1.next_seq();
    c1.bypass("gatekeeper-teleport").map_err(fail_msg)?;
    let menu_pkt = c1
        .wait_packet(seq_menu, timeout, |p| p.opcode == Some(0x0f))
        .map_err(|e| fail_ev("positive gatekeeper submenu did not open", e))?;
    let list_html = decode_npc_html_message(&menu_pkt.body)
        .map(|m| m.html)
        .unwrap_or_default();
    let dest_bypass = extract_first_gatekeeper_dest(&list_html)
        .ok_or_else(|| fail_ev("positive gatekeeper submenu listed no destinations", list_html.chars().take(160).collect::<String>()))?;
    let seq = c1.next_seq();
    c1.bypass(&format!("gatekeeper-teleport {dest_bypass}")).map_err(fail_msg)?;
    let _gk_pos = c1
        .wait_packet(seq, timeout, |p| p.opcode == Some(0x28))
        .map_err(|e| fail_ev(format!("positive gatekeeper teleport '{dest_bypass}' failed"), e))?;
    // Re-open Clarissa and verify diamond-exchange menu is also served when karma == 0.
    let (_, _) = talk_to_npc_at(c1, GATEKEEPER_CLARISSA_ID, GATEKEEPER_CLARISSA_SPOT, timeout)
        .map_err(|e| fail_ev("positive gatekeeper re-talk for diamond-exchange failed", e))?;
    let seq_de = c1.next_seq();
    c1.bypass("diamond-exchange").map_err(fail_msg)?;
    let p_de = c1
        .wait_packet(seq_de, timeout, |p| p.opcode == Some(0x0f))
        .map_err(|e| fail_ev("positive gatekeeper diamond-exchange did not emit NpcHtml (0x0f)", e))?;
    drain_trailing_action_failed(c1, p_de.seq);

    let (_, _) = talk_to_npc_at(c1, FISHERMAN_KLAUS_ID, FISHERMAN_KLAUS_SPOT, timeout)
        .map_err(|e| fail_ev("positive fisherman talk failed", e))?;
    let seq_f = c1.next_seq();
    c1.bypass("buy-shop npc").map_err(fail_msg)?;
    let p_fb = c1
        .wait_packet(seq_f, timeout, |p| p.opcode == Some(0x11))
        .map_err(|e| fail_ev("positive fisherman buy-shop did not open BuyList (0x11)", e))?;
    drain_trailing_action_failed(c1, p_fb.seq);
    let seq_fs = c1.next_seq();
    c1.bypass("sell-shop").map_err(fail_msg)?;
    let p_fs = c1
        .wait_packet(seq_fs, timeout, |p| p.opcode == Some(0x10))
        .map_err(|e| fail_ev("positive fisherman sell-shop did not open SellList (0x10)", e))?;
    drain_trailing_action_failed(c1, p_fs.seq);
    let seq_fi = c1.next_seq();
    c1.bypass("fisherman info").map_err(fail_msg)?;
    let p_fi = c1
        .wait_packet(seq_fi, timeout, |p| p.opcode == Some(0x0f))
        .map_err(|e| fail_ev("positive fisherman info did not emit NpcHtml (0x0f)", e))?;
    drain_trailing_action_failed(c1, p_fi.seq);
    let seq_fl = c1.next_seq();
    c1.bypass("fisherman learn").map_err(fail_msg)?;
    let p_fl = c1
        .wait_packet(seq_fl, timeout, |p| p.opcode == Some(0x0f))
        .map_err(|e| fail_ev("positive fisherman learn did not emit NpcHtml (0x0f)", e))?;
    drain_trailing_action_failed(c1, p_fl.seq);

    let (_, _) = talk_to_npc_at(c1, GALLADUCCI_ID, GALLADUCCI_SPOT, timeout)
        .map_err(|e| fail_ev("positive multisell NPC talk failed", e))?;
    let seq_ms = c1.next_seq();
    c1.bypass(&format!("multisell {GALLADUCCI_ID}")).map_err(fail_msg)?;
    let p_msl = c1
        .wait_packet(seq_ms, timeout, |p| p.opcode == Some(0xd0))
        .map_err(|e| fail_ev("positive multisell did not emit 0xd0", e))?;
    drain_trailing_action_failed(c1, p_msl.seq);

    // Legitimately gain positive karma by PKing unflagged victim outside peace zone.
    admin_set_level(c1, 60, timeout).map_err(fail_msg)?;
    admin_set_level(c2, 1, timeout).map_err(fail_msg)?;
    if let Ok(items) = admin_shop_buy(c1, "weapon-c", 71, 1, timeout)
        && let Some(wpn) = items.iter().find(|i| i.item_id == 71)
    {
        let _ = c1.use_item(wpn.object_id); // equip C-grade Flamberge for reliable PK kill
        c1.pump(Duration::from_millis(120));
    }
    let (karma, pk) = kill_char_for_pk(c1, killer_name, c2, victim_name, db_path, OPEN_FIELD_SPOT, timeout)
        .map_err(|e| fail_ev("PK setup failed", e))?;
    if karma <= 0 || pk <= 0 {
        return Err(fail_ev(
            "PK did not produce positive karma and pk count",
            format!("karma={karma}, pk={pk}"),
        ));
    }

    let adena_before = read_char_adena_ro(db_path, killer_name).map_err(fail_msg)?;

    // Negative controls: merchant (buy+sell), warehouse (deposit+withdraw), gatekeeper,
    // fisherman (buy+sell+learn), and multisell must ALL refuse karma > 0 with Speak (0x4a)
    // + ActionFailed (0x25) and emit zero service/teleport packets.
    let mut violations = Vec::new();
    let (_, _) = talk_to_npc_at(c1, MERCHANT_HELVETIA_ID, MERCHANT_HELVETIA_SPOT, timeout)
        .map_err(fail_msg)?;
    assert_karma_refused(c1, "merchant_7081_buy", "buy-shop npc", 0x11, &mut violations)?;
    assert_karma_refused(c1, "merchant_7081_sell", "sell-shop", 0x10, &mut violations)?;

    let (_, _) = talk_to_npc_at(c1, WAREHOUSE_WILFORD_ID, WAREHOUSE_WILFORD_SPOT, timeout)
        .map_err(fail_msg)?;
    assert_karma_refused(c1, "warehouse_7005_deposit", "warehouse deposit", 0x41, &mut violations)?;
    assert_karma_refused(c1, "warehouse_7005_withdraw", "warehouse withdraw", 0x42, &mut violations)?;

    let (_, _) = talk_to_npc_at(c1, GATEKEEPER_CLARISSA_ID, GATEKEEPER_CLARISSA_SPOT, timeout)
        .map_err(fail_msg)?;
    assert_karma_refused(
        c1,
        "gatekeeper_7080_teleport",
        &format!("gatekeeper-teleport {dest_bypass}"),
        0x28,
        &mut violations,
    )?;
    assert_karma_refused(
        c1,
        "gatekeeper_7080_diamond_exchange",
        "diamond-exchange",
        0x0f,
        &mut violations,
    )?;

    let (_, _) = talk_to_npc_at(c1, FISHERMAN_KLAUS_ID, FISHERMAN_KLAUS_SPOT, timeout)
        .map_err(fail_msg)?;
    assert_karma_refused(c1, "fisherman_8579_buy", "buy-shop npc", 0x11, &mut violations)?;
    assert_karma_refused(c1, "fisherman_8579_sell", "sell-shop", 0x10, &mut violations)?;
    assert_karma_refused(c1, "fisherman_8579_info", "fisherman info", 0x0f, &mut violations)?;
    assert_karma_refused(c1, "fisherman_8579_learn", "fisherman learn", 0x0f, &mut violations)?;

    let (_, _) = talk_to_npc_at(c1, GALLADUCCI_ID, GALLADUCCI_SPOT, timeout)
        .map_err(fail_msg)?;
    assert_karma_refused(
        c1,
        "multisell_7097",
        &format!("multisell {GALLADUCCI_ID}"),
        0xd0,
        &mut violations,
    )?;

    // Floran Village chaotic sanctuary positive control: Grocer Pano (7078) serves karma > 0.
    let (_, _) = talk_to_npc_at(c1, PANO_ID, PANO_SPOT, timeout).map_err(fail_msg)?;
    let seq_pb = c1.next_seq();
    c1.bypass("buy-shop npc").map_err(fail_msg)?;
    match c1.wait_packet(seq_pb, timeout, |p| p.opcode == Some(0x11)) {
        Ok(p) => drain_trailing_action_failed(c1, p.seq),
        Err(_) => violations.push("floran_pano_7078_refused_buy_for_karma_player".to_string()),
    }
    let seq_ps = c1.next_seq();
    c1.bypass("sell-shop").map_err(fail_msg)?;
    match c1.wait_packet(seq_ps, timeout, |p| p.opcode == Some(0x10)) {
        Ok(p) => drain_trailing_action_failed(c1, p.seq),
        Err(_) => violations.push("floran_pano_7078_refused_sell_for_karma_player".to_string()),
    }

    let adena_after = read_char_adena_ro(db_path, killer_name).map_err(fail_msg)?;
    if adena_after != adena_before {
        violations.push(format!("adena_changed_during_karma_refusal({adena_before}->{adena_after})"));
    }

    if !violations.is_empty() {
        return Err(fail_ev(
            format!("regular service NPC(s) served or mis-refused karma={karma} pk={pk} player"),
            violations.join("; "),
        ));
    }
    Ok(format!(
        "karma={karma} pk={pk}: merchant(buy/sell), warehouse(deposit/withdraw), gatekeeper(teleport/diamond-exchange), fisherman(buy/sell/info/learn), and multisell refused with 0x4a+0x25; Floran Pano(7078) served buy/sell; karma==0 paired positive controls passed"
    ))
}

fn check_4_2_multisell_list_tax_enchant(
    c1: &mut C4WireClient,
    db_path: &Path,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();

    // 1. Positive control: talk to Galladucci (7097), open his own multisell list (7097), decode 0xd0.
    let (_, _) = talk_to_npc_at(c1, GALLADUCCI_ID, GALLADUCCI_SPOT, timeout).map_err(fail_msg)?;
    let seq = c1.next_seq();
    c1.bypass(&format!("multisell {GALLADUCCI_ID}")).map_err(fail_msg)?;
    let ms_pkt = c1
        .wait_packet(seq, timeout, |p| p.opcode == Some(0xd0))
        .map_err(|e| fail_ev("positive Galladucci multisell 7097 failed to send MultiSellList (0xd0)", e))?;
    drain_trailing_action_failed(c1, ms_pkt.seq);
    let ms = decode_multi_sell_list(&ms_pkt.body)
        .map_err(|e| fail_ev("decode MultiSellList (0xd0) failed", e.to_string()))?;
    if ms.list_id != GALLADUCCI_ID || ms.entries.len() != 15 {
        gaps.push(format!(
            "galladucci_7097_unexpected_list(id={},entries={})",
            ms.list_id,
            ms.entries.len()
        ));
    }

    // Cross-NPC authorization negative controls: Galladucci (7097) MUST refuse Alexandria (7098),
    // blacksmith list (1001), and bogus list (999999) to prevent cross-town spoofing / tax arbitrage.
    for denied in [ALEXANDRIA_ID, BLACKSMITH_D_EXCHANGE_LIST_ID, 999_999] {
        let seq_deny = c1.next_seq();
        c1.bypass(&format!("multisell {denied}")).map_err(fail_msg)?;
        c1.pump(Duration::from_millis(250));
        if c1.packets_from(seq_deny).any(|p| p.opcode == Some(0xd0))
            || !c1.packets_from(seq_deny).any(|p| p.opcode == Some(0x25))
        {
            gaps.push(format!("galladucci_7097_did_not_refuse_unauthorized_list_{denied}"));
        }
    }

    // Re-open 7097 and verify mismatched list_id (7098) and missing-ingredient choose fail cleanly.
    let seq_re7097 = c1.next_seq();
    c1.bypass(&format!("multisell {GALLADUCCI_ID}")).map_err(fail_msg)?;
    let p_re7097 = c1
        .wait_packet(seq_re7097, timeout, |p| p.opcode == Some(0xd0))
        .map_err(|e| fail_ev("Galladucci 7097 reopen failed", e))?;
    drain_trailing_action_failed(c1, p_re7097.seq);
    let adena_before = read_char_adena_ro(db_path, CHAR_1).map_err(fail_msg)?;
    let seq_mismatch = c1.next_seq();
    c1.multisell_choose(ALEXANDRIA_ID, 100_000, 1).map_err(fail_msg)?;
    if c1.wait_packet(seq_mismatch, timeout, |p| p.opcode == Some(0x25)).is_err() {
        gaps.push("mismatched_list_id_choose_not_rejected_0x25".to_string());
    }
    let seq_short = c1.next_seq();
    c1.multisell_choose(GALLADUCCI_ID, 100_000, 1).map_err(fail_msg)?;
    if c1.wait_packet(seq_short, timeout, |p| p.opcode == Some(0x25)).is_err() {
        gaps.push("insufficient_ingredients_choose_not_rejected_0x25".to_string());
    }
    let adena_after = read_char_adena_ro(db_path, CHAR_1).map_err(fail_msg)?;
    if adena_after != adena_before {
        gaps.push(format!(
            "multisell_choose_without_ingredients_changed_adena({adena_before}->{adena_after})"
        ));
    }

    // Positive control: Alexandria (7098) opens her own 23-entry armor list.
    let (_, _) = talk_to_npc_at(c1, ALEXANDRIA_ID, ALEXANDRIA_SPOT, timeout).map_err(fail_msg)?;
    let seq_alex = c1.next_seq();
    c1.bypass(&format!("multisell {ALEXANDRIA_ID}")).map_err(fail_msg)?;
    let alex_pkt = c1
        .wait_packet(seq_alex, timeout, |p| p.opcode == Some(0xd0))
        .map_err(|e| fail_ev("Alexandria 7098 own list failed", e))?;
    drain_trailing_action_failed(c1, alex_pkt.seq);
    let alex = decode_multi_sell_list(&alex_pkt.body)
        .map_err(|e| fail_ev("decode Alexandria 7098 failed", e.to_string()))?;
    if alex.list_id != ALEXANDRIA_ID || alex.entries.len() != 23 {
        gaps.push(format!(
            "alexandria_7098_unexpected_list(id={},entries={})",
            alex.list_id,
            alex.entries.len()
        ));
    }

    // 2. Live duty-free exchange at Galladucci (7097): buy exact crystals via admin-shop, forge Flamberge (71).
    let _ = admin_shop_buy(c1, "supply-crystals", CRYSTAL_C_ID, 573, timeout)
        .map_err(|e| fail_ev("admin-shop buy C crystals failed", e))?;
    let _ = admin_shop_buy(c1, "supply-crystals", CRYSTAL_D_ID, 2865, timeout)
        .map_err(|e| fail_ev("admin-shop buy D crystals failed", e))?;
    let (_, _) = talk_to_npc_at(c1, GALLADUCCI_ID, GALLADUCCI_SPOT, timeout).map_err(fail_msg)?;
    let seq_g2 = c1.next_seq();
    c1.bypass(&format!("multisell {GALLADUCCI_ID}")).map_err(fail_msg)?;
    let g2_pkt = c1
        .wait_packet(seq_g2, timeout, |p| p.opcode == Some(0xd0))
        .map_err(|e| fail_ev("Galladucci reopen 0xd0 failed", e))?;
    drain_trailing_action_failed(c1, g2_pkt.seq);
    let seq_buy71 = c1.next_seq();
    c1.multisell_choose(GALLADUCCI_ID, 100_000, 1).map_err(fail_msg)?;
    let inv71_pkt = c1
        .wait_packet(seq_buy71, timeout, |p| p.opcode == Some(0x1b))
        .map_err(|e| fail_ev("duty_free multisell 7097 exchange did not emit ItemsList (0x1b)", e))?;
    let inv71 = decode_items_list(&inv71_pkt.body)
        .map_err(|e| fail_ev("decode ItemsList after 7097 exchange", e.to_string()))?;
    if !inv71.items.iter().any(|it| it.item_id == 71) {
        gaps.push("galladucci_7097_exchange_missing_flamberge_71".to_string());
    }
    let db_c = read_item_counts_and_enchants_ro(db_path, CHAR_1, CRYSTAL_C_ID).map_err(fail_msg)?;
    let db_d = read_item_counts_and_enchants_ro(db_path, CHAR_1, CRYSTAL_D_ID).map_err(fail_msg)?;
    if !db_c.is_empty() || !db_d.is_empty() {
        gaps.push(format!("galladucci_7097_did_not_consume_crystals(c={db_c:?},d={db_d:?})"));
    }
    let seq_dup = c1.next_seq();
    c1.multisell_choose(GALLADUCCI_ID, 100_000, 1).map_err(fail_msg)?;
    if c1.wait_packet(seq_dup, timeout, |p| p.opcode == Some(0x25)).is_err() {
        gaps.push("galladucci_7097_repeat_without_crystals_not_rejected".to_string());
    }

    // 3. Live keep_enchanted + list-id independence (7300 -> 1001) + ownerless-0%-tax exchange:
    // buy Saber (123) + 2x D-grade weapon enchant scrolls (955), enchant to +2 live via TCP,
    // verify Pushkin's dialog HTML exposes `multisell 1001`, exchange Saber +2 + 1000 Adena -> Hand Axe +2.
    let inv_saber = admin_shop_buy(c1, "weapon-d", 123, 1, timeout)
        .map_err(|e| fail_ev("admin-shop buy Saber (123) failed", e))?;
    let saber_obj_id = inv_saber
        .iter()
        .find(|it| it.item_id == 123 && it.enchant == 0)
        .map(|it| it.object_id)
        .ok_or_else(|| fail_msg("missing purchased Saber (123)"))?;
    for step in 1..=2 {
        let inv_scr = admin_shop_buy(c1, "enchant-weapon-normal", 955, 1, timeout)
            .map_err(|e| fail_ev(format!("admin-shop buy scroll 955 step {step}"), e))?;
        let scr_obj_id = inv_scr
            .iter()
            .find(|it| it.item_id == 955)
            .map(|it| it.object_id)
            .ok_or_else(|| fail_msg("missing purchased enchant scroll 955"))?;
        enchant_item_live(c1, scr_obj_id, saber_obj_id, timeout)
            .map_err(|e| fail_ev(format!("live enchant Saber to +{step} failed"), e))?;
    }
    let db_saber = read_item_counts_and_enchants_ro(db_path, CHAR_1, 123).map_err(fail_msg)?;
    if db_saber.first().map(|r| r.2) != Some(2) {
        return Err(fail_ev(
            "pre-exchange Saber DB enchant != 2",
            format!("{db_saber:?}"),
        ));
    }

    let (_, pushkin_html) = talk_to_npc_at(c1, PUSHKIN_ID, PUSHKIN_SPOT, timeout).map_err(fail_msg)?;
    if !pushkin_html.contains(&format!("bypass -h multisell {BLACKSMITH_D_EXCHANGE_LIST_ID}")) {
        gaps.push(format!(
            "pushkin_7300_html_missing_multisell_{BLACKSMITH_D_EXCHANGE_LIST_ID}_link"
        ));
    }
    // Cross-NPC denial on Pushkin (7300): refuse Galladucci (7097) and another smith's station (7846).
    for denied in [GALLADUCCI_ID, 7846] {
        let seq_deny = c1.next_seq();
        c1.bypass(&format!("multisell {denied}")).map_err(fail_msg)?;
        c1.pump(Duration::from_millis(250));
        if c1.packets_from(seq_deny).any(|p| p.opcode == Some(0xd0))
            || !c1.packets_from(seq_deny).any(|p| p.opcode == Some(0x25))
        {
            gaps.push(format!("pushkin_7300_did_not_refuse_unauthorized_list_{denied}"));
        }
    }

    let seq_1001 = c1.next_seq();
    c1.bypass(&format!("multisell {BLACKSMITH_D_EXCHANGE_LIST_ID}")).map_err(fail_msg)?;
    let pkt_1001 = c1
        .wait_packet(seq_1001, timeout, |p| p.opcode == Some(0xd0))
        .map_err(|e| fail_ev("multisell 1001 did not emit MultiSellList (0xd0)", e))?;
    drain_trailing_action_failed(c1, pkt_1001.seq);
    let ms_1001 = decode_multi_sell_list(&pkt_1001.body)
        .map_err(|e| fail_ev("decode multisell 1001 failed", e.to_string()))?;
    if ms_1001.list_id != BLACKSMITH_D_EXCHANGE_LIST_ID {
        gaps.push(format!(
            "multisell_1001_wrong_list_id({})",
            ms_1001.list_id
        ));
    }
    let entry_100_002 = ms_1001
        .entries
        .iter()
        .find(|e| e.entry_id == 100_002)
        .ok_or_else(|| fail_ev("multisell 1001 missing +2 Saber entry 100_002", format!("{:?}", ms_1001.entries.first())))?;
    if entry_100_002.product_id != 156
        || entry_100_002.product_enchant != 2
        || entry_100_002.ingredient_enchants.first().copied() != Some(2)
        || entry_100_002.ingredients.get(1).copied() != Some((57, 1_000))
    {
        gaps.push(format!("multisell_1001_entry_mismatch({entry_100_002:?})"));
    }

    // Negative: wrong enchant (+5) must be rejected without mutation.
    let adena_pre_exch = read_char_adena_ro(db_path, CHAR_1).map_err(fail_msg)?;
    let seq_bad_ench = c1.next_seq();
    c1.multisell_choose(BLACKSMITH_D_EXCHANGE_LIST_ID, 100_005, 1).map_err(fail_msg)?;
    if c1.wait_packet(seq_bad_ench, timeout, |p| p.opcode == Some(0x25)).is_err() {
        gaps.push("multisell_1001_wrong_enchant_not_rejected".to_string());
    }

    // Positive: exchange Saber +2 + 1000 Adena -> Hand Axe +2.
    let seq_exch = c1.next_seq();
    c1.multisell_choose(BLACKSMITH_D_EXCHANGE_LIST_ID, 100_002, 1).map_err(fail_msg)?;
    let exch_inv_pkt = c1
        .wait_packet(seq_exch, timeout, |p| p.opcode == Some(0x1b))
        .map_err(|e| fail_ev("keep_enchanted multisell 1001 exchange failed", e))?;
    let exch_inv = decode_items_list(&exch_inv_pkt.body)
        .map_err(|e| fail_ev("decode ItemsList after 1001 exchange", e.to_string()))?;
    if !exch_inv.items.iter().any(|it| it.item_id == 156 && it.enchant == 2) {
        gaps.push("multisell_1001_hand_axe_did_not_preserve_plus_2".to_string());
    }
    let db_axe = read_item_counts_and_enchants_ro(db_path, CHAR_1, 156).map_err(fail_msg)?;
    let db_saber_after = read_item_counts_and_enchants_ro(db_path, CHAR_1, 123).map_err(fail_msg)?;
    let adena_post_exch = read_char_adena_ro(db_path, CHAR_1).map_err(fail_msg)?;
    if db_axe.first().map(|r| r.2) != Some(2) || !db_saber_after.is_empty() {
        gaps.push(format!("multisell_1001_db_mismatch(axe={db_axe:?},saber={db_saber_after:?})"));
    }
    if adena_post_exch != adena_pre_exch - 1_000 {
        gaps.push(format!(
            "multisell_1001_ownerless_fee_mismatch({adena_pre_exch}->{adena_post_exch})"
        ));
    }

    // 4. Non-vacuous negative control: buy 2x Saber (123) and enchant BOTH to +1 live via TCP
    // before verifying dual-sword smith 7300 (keep_enchanted=false) rejects both +0 and +1 entries.
    let mut enchanted_saber_ids = Vec::new();
    for idx in 1..=2 {
        let inv_s = admin_shop_buy(c1, "weapon-d", 123, 1, timeout)
            .map_err(|e| fail_ev(format!("admin-shop buy Saber {idx}/2 failed"), e))?;
        let obj_id = inv_s
            .iter()
            .find(|it| it.item_id == 123 && it.enchant == 0 && !enchanted_saber_ids.contains(&it.object_id))
            .map(|it| it.object_id)
            .ok_or_else(|| fail_msg(format!("missing Saber {idx}/2 for 7300 negative control")))?;
        let inv_scr = admin_shop_buy(c1, "enchant-weapon-normal", 955, 1, timeout)
            .map_err(|e| fail_ev(format!("admin-shop buy scroll 955 for Saber {idx}/2"), e))?;
        let scr_id = inv_scr
            .iter()
            .find(|it| it.item_id == 955)
            .map(|it| it.object_id)
            .ok_or_else(|| fail_msg("missing scroll 955 for 7300 negative control"))?;
        enchant_item_live(c1, scr_id, obj_id, timeout)
            .map_err(|e| fail_ev(format!("enchant Saber {idx}/2 to +1 failed"), e))?;
        enchanted_saber_ids.push(obj_id);
    }
    let db_sabers_pre7300 = read_item_counts_and_enchants_ro(db_path, CHAR_1, 123).map_err(fail_msg)?;
    if db_sabers_pre7300.len() != 2 || !db_sabers_pre7300.iter().all(|r| r.2 == 1) {
        return Err(fail_ev(
            "7300 negative control precondition failed: expected 2x Saber +1",
            format!("{db_sabers_pre7300:?}"),
        ));
    }

    let (_, _) = talk_to_npc_at(c1, PUSHKIN_ID, PUSHKIN_SPOT, timeout).map_err(fail_msg)?;
    let seq_7300 = c1.next_seq();
    c1.bypass(&format!("multisell {PUSHKIN_ID}")).map_err(fail_msg)?;
    let p_7300 = c1
        .wait_packet(seq_7300, timeout, |p| p.opcode == Some(0xd0))
        .map_err(|e| fail_ev("Pushkin 7300 multisell open failed", e))?;
    drain_trailing_action_failed(c1, p_7300.seq);
    for eid in [100_000, 100_001] {
        let seq_7300_neg = c1.next_seq();
        c1.multisell_choose(PUSHKIN_ID, eid, 1).map_err(fail_msg)?;
        if c1.wait_packet(seq_7300_neg, timeout, |p| p.opcode == Some(0x25)).is_err() {
            gaps.push(format!("dual_sword_7300_did_not_reject_entry_{eid}_with_plus1_sabers"));
        }
    }
    let db_sabers_post7300 = read_item_counts_and_enchants_ro(db_path, CHAR_1, 123).map_err(fail_msg)?;
    let db_dual_post7300 = read_item_counts_and_enchants_ro(db_path, CHAR_1, 2516).map_err(fail_msg)?;
    if db_sabers_post7300.len() != 2 || !db_dual_post7300.is_empty() {
        gaps.push(format!(
            "dual_sword_7300_mutated_plus1_sabers(sabers={db_sabers_post7300:?},dual={db_dual_post7300:?})"
        ));
    }

    if !gaps.is_empty() {
        return Err(fail_ev(
            "multisell parity or authorization failure",
            gaps.join("; "),
        ));
    }
    Ok("multisell per-NPC allowlist, list-id independence (7300->1001, dialog-linked), duty-free luxury exchange (71), live keep_enchanted +2 exchange (Saber+2->HandAxe+2, ownerless 0% fee=1000), and non-vacuous 2x Saber+1 dual-sword rejection verified; positive >0% castle tax remains unit-tested only".to_string())
}

fn check_4_3_quest_limit_16(
    c1: &mut C4WireClient,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    admin_set_level(c1, 30, timeout).map_err(fail_msg)?;
    let mut accepted = Vec::new();
    let mut failures = Vec::new();

    // Accept first 16 distinct quests via real NPC dialogs.
    for &(qid, npc_id, spot) in &QUEST_FIXTURES[..16] {
        if let Err(e) = talk_to_npc_at(c1, npc_id, spot, timeout) {
            failures.push(format!("q{qid}_npc{npc_id}_talk:{e}"));
            continue;
        }
        let seq = c1.next_seq();
        if let Err(e) = c1.bypass(&format!("quest {qid} start")) {
            failures.push(format!("q{qid}_send:{e}"));
            continue;
        }
        c1.pump(Duration::from_millis(220));
        let in_list = c1
            .packet_log()
            .iter()
            .rev()
            .take_while(|p| p.seq >= seq)
            .find_map(|p| (p.opcode == Some(0x80)).then(|| decode_quest_list(&p.body).ok()).flatten())
            .is_some_and(|list| list.iter().any(|e| e.quest_id == qid));
        if in_list {
            accepted.push(qid);
        } else {
            failures.push(format!("q{qid}_not_in_quest_list_after_start"));
        }
    }

    if accepted.len() < 16 {
        return Err(fail_ev(
            format!("positive control accepted only {}/16 quests", accepted.len()),
            failures.join("; "),
        ));
    }

    // Negative control: 17th quest MUST be rejected when 16 quests are active.
    let (q17, npc17, spot17) = QUEST_FIXTURES[16];
    talk_to_npc_at(c1, npc17, spot17, timeout).map_err(fail_msg)?;
    c1.bypass(&format!("quest {q17} start")).map_err(fail_msg)?;
    c1.pump(Duration::from_millis(300));
    let seq_ql17 = c1.next_seq();
    c1.quest_list().map_err(fail_msg)?;
    let ql17 = c1
        .wait_packet(seq_ql17, timeout, |p| p.opcode == Some(0x80))
        .map_err(fail_msg)?;
    let entries17 = decode_quest_list(&ql17.body).map_err(|e| fail_msg(format!("decode 0x80: {e}")))?;
    let q17_accepted = entries17.iter().any(|e| e.quest_id == q17);
    let count_after_17 = entries17.len();

    // Slot release check: abort first quest, re-check list length, then verify q17 IS NOW ACCEPTED!
    let abort_q = accepted[0];
    c1.quest_abort(abort_q).map_err(fail_msg)?;
    c1.pump(Duration::from_millis(250));
    let seq_ql_after = c1.next_seq();
    c1.quest_list().map_err(fail_msg)?;
    let ql_after = c1
        .wait_packet(seq_ql_after, timeout, |p| p.opcode == Some(0x80))
        .map_err(fail_msg)?;
    let entries_after =
        decode_quest_list(&ql_after.body).map_err(|e| fail_msg(format!("decode 0x80 after abort: {e}")))?;

    let mut q17_accepted_after_abort = false;
    if !q17_accepted {
        talk_to_npc_at(c1, npc17, spot17, timeout).map_err(fail_msg)?;
        let seq_retry = c1.next_seq();
        c1.bypass(&format!("quest {q17} start")).map_err(fail_msg)?;
        c1.pump(Duration::from_millis(300));
        c1.quest_list().map_err(fail_msg)?;
        let ql_retry = c1
            .wait_packet(seq_retry, timeout, |p| p.opcode == Some(0x80))
            .map_err(fail_msg)?;
        let entries_retry =
            decode_quest_list(&ql_retry.body).map_err(|e| fail_msg(format!("decode 0x80 retry: {e}")))?;
        q17_accepted_after_abort = entries_retry.iter().any(|e| e.quest_id == q17);
    }

    if q17_accepted || count_after_17 > 16 {
        return Err(fail_ev(
            format!("server allowed >16 active quests (count={count_after_17}, q{q17} accepted={q17_accepted})"),
            format!("accepted_first_16={accepted:?}, count_after_17={count_after_17}, count_after_abort={}", entries_after.len()),
        ));
    }
    if !q17_accepted_after_abort {
        return Err(fail_ev(
            format!("q{q17} failed to accept even after aborting q{abort_q} freed a slot (count_after_abort={})", entries_after.len()),
            format!("accepted_first_16={accepted:?}, q17_npc={npc17}"),
        ));
    }
    Ok(format!(
        "16 active quests accepted, 17th (q{q17}) rejected, abort q{abort_q} freed slot and q{q17} accepted (count=16)"
    ))
}

fn load_npc_templates_and_spawns(data_dir: &Path) -> Result<(BTreeSet<i32>, BTreeSet<i32>), String> {
    let mut templates = BTreeSet::new();
    let npcs_dir = data_dir.join("Npcs");
    let entries = fs::read_dir(&npcs_dir)
        .map_err(|e| format!("read {}: {e}", npcs_dir.display()))?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) != Some("json")
            || p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with('.'))
        {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&p) else { continue };
        let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&raw) else { continue };
        for item in arr {
            if let Some(id) = item.get("selfId").and_then(Value::as_i64).and_then(|v| i32::try_from(v).ok()) {
                templates.insert(id);
            }
        }
    }
    let mut spawned = BTreeSet::new();
    let spawns_dir = npcs_dir.join("Spawns");
    let spawn_entries = fs::read_dir(&spawns_dir)
        .map_err(|e| format!("read {}: {e}", spawns_dir.display()))?;
    for entry in spawn_entries.flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) != Some("json")
            || p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with('.'))
        {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&p) else { continue };
        let Ok(Value::Array(areas)) = serde_json::from_str::<Value>(&raw) else { continue };
        for area in areas {
            if let Some(spawns) = area.get("spawns").and_then(Value::as_array) {
                for sp in spawns {
                    if let Some(id) = sp.get("selfId").and_then(Value::as_i64).and_then(|v| i32::try_from(v).ok()) {
                        spawned.insert(id);
                    }
                }
            }
        }
    }
    Ok((templates, spawned))
}

fn load_all_item_ids(data_dir: &Path) -> Result<BTreeSet<i32>, String> {
    let mut ids = BTreeSet::new();
    for sub in ["Items/Weapons", "Items/Armors", "Items/Others", "Items/QuestItems"] {
        let dir = data_dir.join(sub);
        if !dir.is_dir() {
            continue;
        }
        let entries = fs::read_dir(&dir).map_err(|e| format!("read {}: {e}", dir.display()))?;
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) != Some("json")
                || p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with('.'))
            {
                continue;
            }
            let Ok(raw) = fs::read_to_string(&p) else { continue };
            let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&raw) else { continue };
            for item in arr {
                if let Some(id) = item.get("selfId").and_then(Value::as_i64).and_then(|v| i32::try_from(v).ok()) {
                    ids.insert(id);
                }
            }
        }
    }
    Ok(ids)
}

fn read_char_class_id_ro(db_path: &Path, char_name: &str) -> Result<i32, String> {
    let conn = crate::oracles::open_db_readonly(db_path)?;
    conn.query_row(
        "SELECT classId FROM characters WHERE name = ?1",
        rusqlite::params![char_name],
        |r| r.get::<_, i32>(0),
    )
    .map_err(|e| format!("read-only classId query '{char_name}': {e}"))
}

fn read_quest_state_ro(
    db_path: &Path,
    char_name: &str,
    quest_id: i32,
) -> Result<Option<(String, String)>, String> {
    let conn = crate::oracles::open_db_readonly(db_path)?;
    match conn.query_row(
        "SELECT q.state, q.variables FROM character_quests q \
         JOIN characters c ON c.id = q.characterId \
         WHERE c.name = ?1 AND q.questId = ?2",
        rusqlite::params![char_name, quest_id],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
    ) {
        Ok(row) => Ok(Some(row)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(format!("read-only quest query '{char_name}' q{quest_id}: {e}")),
    }
}

fn extract_quest_bypass_event(html: &str, quest_id: i32, preferred: &[&str]) -> Option<String> {
    let prefix = format!("bypass -h quest {quest_id} ");
    let mut found = Vec::new();
    let mut rest = html;
    while let Some(idx) = rest.find(&prefix) {
        let after = &rest[idx + prefix.len()..];
        let end = after.find('"')?;
        let ev = after[..end].trim();
        if !ev.is_empty() {
            found.push(ev.to_string());
        }
        rest = &after[end..];
    }
    for pref in preferred {
        if let Some(hit) = found.iter().find(|e| e.as_str() == *pref) {
            return Some(hit.clone());
        }
    }
    found.into_iter().next()
}

fn open_quest_dialog_at(
    c: &mut C4WireClient,
    npc_id: i32,
    spot: (i32, i32, i32),
    quest_id: i32,
    timeout: Duration,
) -> Result<String, String> {
    let (_, mut html) = talk_to_npc_at(c, npc_id, spot, timeout)?;
    let quest_menu_cmd = format!("bypass -h html {npc_id}-quest");
    if html.contains(&quest_menu_cmd) {
        let seq = c.next_seq();
        c.bypass(&format!("html {npc_id}-quest"))?;
        let pkt = c
            .wait_packet(seq, timeout, |p| p.opcode == Some(0x0f))
            .map_err(|e| format!("npc {npc_id} quest menu wait NpcHtmlMessage: {e}"))?;
        html = decode_npc_html_message(&pkt.body)
            .map_err(|e| format!("decode npc {npc_id} quest menu NpcHtmlMessage: {e}"))?
            .html;
    }
    let show_cmd = format!("bypass -h quest {quest_id} show_quest");
    if html.contains(&show_cmd) {
        let seq = c.next_seq();
        c.bypass(&format!("quest {quest_id} show_quest"))?;
        let pkt = c
            .wait_packet(seq, timeout, |p| p.opcode == Some(0x0f))
            .map_err(|e| format!("q{quest_id} show_quest wait NpcHtmlMessage: {e}"))?;
        let qhtml = decode_npc_html_message(&pkt.body)
            .map_err(|e| format!("decode q{quest_id} NpcHtmlMessage: {e}"))?;
        return Ok(qhtml.html);
    }
    Ok(html)
}

fn request_quest_list(c: &mut C4WireClient, timeout: Duration) -> Result<Vec<i32>, String> {
    let seq = c.next_seq();
    c.quest_list()?;
    let pkt = c
        .wait_packet(seq, timeout, |p| p.opcode == Some(0x80))
        .map_err(|e| format!("wait QuestList (0x80): {e}"))?;
    let entries = decode_quest_list(&pkt.body).map_err(|e| format!("decode 0x80: {e}"))?;
    Ok(entries.into_iter().map(|e| e.quest_id).collect())
}

fn kill_live_mob_at_spots(
    c: &mut C4WireClient,
    actor_id: i32,
    spots: &[(i32, (i32, i32, i32))],
    excluded: &mut HashSet<i32>,
    max_kill_secs: u64,
    timeout: Duration,
) -> Result<(i32, i32), String> {
    let mut last_err = String::new();
    for &(template_id, spot) in spots {
        let hp_before = latest_hp_mp_for(c, actor_id, 0).0;
        admin_teleport_and_appear(c, spot.0, spot.1, spot.2, timeout)?;
        c.pump(Duration::from_millis(250));
        let mob = match wait_for_mob(c, template_id, true, excluded, 3500.0, Duration::from_secs(3)) {
            Ok(m) => m,
            Err(e) => {
                last_err = format!("mob {template_id} at {spot:?}: {e}");
                continue;
            }
        };
        let (ax, ay, _) = c.actor_loc();
        if dist_2d(ax, ay, mob.x, mob.y) > 120.0 {
            admin_teleport_and_appear(c, mob.x + 25, mob.y, mob.z, timeout)?;
            c.pump(Duration::from_millis(120));
        }
        let seq_kill = c.next_seq();
        select_target(c, mob.object_id, mob.x, mob.y, mob.z, timeout)?;
        let deadline = Instant::now() + Duration::from_secs(max_kill_secs);
        let mut last_send = Instant::now() - Duration::from_secs(2);
        let mut attacks_sent = 0u32;
        while Instant::now() < deadline {
            if last_send.elapsed() >= Duration::from_millis(900) {
                c.attack(mob.object_id, mob.x, mob.y, mob.z, false)?;
                attacks_sent += 1;
                last_send = Instant::now();
            }
            let _ = c.poll_packet(Duration::from_millis(160));
            let mut mob_died = false;
            let mut self_died = false;
            for p in c.packets_from(seq_kill) {
                if p.opcode == Some(0x06) && p.body.len() >= 5 {
                    let dead_oid = i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]);
                    if dead_oid == mob.object_id {
                        mob_died = true;
                        break;
                    }
                    if dead_oid == actor_id {
                        self_died = true;
                    }
                }
            }
            if mob_died {
                excluded.insert(mob.object_id);
                c.pump(Duration::from_millis(180));
                return Ok((template_id, mob.object_id));
            }
            if self_died {
                let hp_after = latest_hp_mp_for(c, actor_id, 0).0;
                let atk_by_actor = c.packets_from(seq_kill).filter(|p| p.opcode == Some(0x05) && p.body.len() >= 5 && i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]) == actor_id).count();
                let msu = c.packets_from(seq_kill).filter(|p| p.opcode == Some(0x48)).count();
                return Err(format!(
                    "actor {actor_id} died killing mob {template_id} oid={} mob=({},{},{}) actor={:?} hp={hp_before:?}->{hp_after:?} attacks_sent={attacks_sent} atk_by_actor={atk_by_actor} msu={msu}",
                    mob.object_id, mob.x, mob.y, mob.z, c.actor_loc()
                ));
            }
        }
        let atk_pkts = c.packets_from(seq_kill).filter(|p| p.opcode == Some(0x05)).count();
        let sys_msgs = c.packets_from(seq_kill).filter(|p| p.opcode == Some(0x64)).count();
        let af_pkts = c.packets_from(seq_kill).filter(|p| p.opcode == Some(0x25)).count();
        let die_ids: Vec<i32> = c
            .packets_from(seq_kill)
            .filter(|p| p.opcode == Some(0x06) && p.body.len() >= 5)
            .map(|p| i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]))
            .collect();
        let hp_after = latest_hp_mp_for(c, actor_id, 0).0;
        let actor_loc = c.actor_loc();
        return Err(format!(
            "timed out killing mob {template_id} oid={} mob=({},{},{}) actor={actor_loc:?} hp={hp_before:?}->{hp_after:?} attacks_sent={attacks_sent} atk_pkts={atk_pkts} af_pkts={af_pkts} sys_msgs={sys_msgs} die_ids={die_ids:?}",
            mob.object_id, mob.x, mob.y, mob.z
        ));
    }
    Err(format!("no alive target mob found across spots: {last_err}"))
}

fn accept_and_abort_live_quest(
    c: &mut C4WireClient,
    npc_id: i32,
    spot: (i32, i32, i32),
    quest_id: i32,
    preferred_events: &[&str],
    timeout: Duration,
) -> Result<(), String> {
    let html = open_quest_dialog_at(c, npc_id, spot, quest_id, timeout)?;
    let ev = extract_quest_bypass_event(&html, quest_id, preferred_events)
        .ok_or_else(|| format!("q{quest_id}_npc_{npc_id}_missing_start_link:{html}"))?;
    c.bypass(&format!("quest {quest_id} {ev}"))?;
    c.pump(Duration::from_millis(220));
    let ids = request_quest_list(c, timeout)?;
    if !ids.contains(&quest_id) {
        return Err(format!("q{quest_id}_not_in_questlist_after_accept:{ids:?}"));
    }
    c.quest_abort(quest_id)?;
    c.pump(Duration::from_millis(180));
    let after = request_quest_list(c, timeout)?;
    if after.contains(&quest_id) {
        return Err(format!("q{quest_id}_abort_did_not_clear_questlist:{after:?}"));
    }
    Ok(())
}

fn check_4_4_quest_registry_completeness(
    game_port: u16,
    c1: &mut C4WireClient,
    db_path: &Path,
    data_dir: &Path,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    // 1. Live negative controls: nonexistent quest 99999 and disabled quest 11 must be rejected.
    c1.bypass("quest 99999 start").map_err(fail_msg)?;
    c1.bypass("quest 11 start").map_err(fail_msg)?;
    c1.pump(Duration::from_millis(250));
    let bad_ids = request_quest_list(c1, timeout).map_err(fail_msg)?;
    if bad_ids.contains(&99999) || bad_ids.contains(&11) {
        return Err(fail_ev(
            "negative control failed: nonexistent/disabled quest appeared in QuestList",
            format!("entries={bad_ids:?}"),
        ));
    }

    // 2. Live TCP positive controls across ALL 9 quest families AND ALL 10 new 600-series quests
    // on an isolated character so deleting any family handler from l2-server::QuestRegistry fails.
    const REG_ACC: &str = "headless_qr1";
    const REG_CHAR: &str = "HeadlessRegOne";
    const TEMPLE_PRIEST_DION: (i32, (i32, i32, i32)) = (7070, (15_795, 142_347, -2_680));
    let mut gaps = Vec::new();
    match login_or_create_char(game_port, REG_ACC, REG_CHAR, 0, timeout) {
        Ok((mut qr, _)) => {
            let pos_res = (|| -> Result<(), String> {
                // Lv 15: Family 1 (beginner Q257), Family 2 (low_level Q259), Family 3 (scripted Q151).
                admin_set_level(&mut qr, 15, timeout)?;
                accept_and_abort_live_quest(&mut qr, 7039, (-82_236, 241_573, -3_728), 257, &["start"], timeout)?;
                accept_and_abort_live_quest(&mut qr, 7497, (-114_685, 222_291, -2_925), 259, &["start"], timeout)?;
                accept_and_abort_live_quest(&mut qr, 7050, (-84_057, 242_832, -3_729), 151, &["start"], timeout)?;

                // Lv 75: Family 4 (all 10 new 600-series mid_quest handlers), Family 6 (forest_watch Q1002),
                // Family 7 (recipe_contract Q1007), Family 9 (clan Q501 & Q503 dialog + neg accept).
                admin_set_level(&mut qr, 75, timeout)?;
                for &(qid, npc_id, spot) in &[
                    (601, 8683, (183_553, -53_453, -1_904)),
                    (602, 8683, (183_553, -53_453, -1_904)),
                    (617, 8539, (180_352, -111_888, -5_824)),
                    (618, 8540, (183_664, -114_944, -3_336)),
                    (623, 8521, (149_540, -112_690, -2_064)),
                    (624, 8521, (149_540, -112_690, -2_064)),
                    (626, 8517, (72_704, -72_480, -4_480)),
                    (627, 8518, (68_064, -71_712, -3_736)),
                    (632, 8522, (51_899, -54_771, -3_160)),
                    (633, 8388, (59_626, -41_684, -3_000)),
                    (1002, 8340, (42_596, -47_988, -792)),
                    (1007, 7862, (143_776, 23_936, -2_118)),
                ] {
                    accept_and_abort_live_quest(&mut qr, npc_id, spot, qid, &["start"], timeout)?;
                }

                // Family 9 (clan): Q501 (Rodemai 7756) & Q503 (Athebaldt 7760) live dialog + gate reject.
                for &(qid, npc_id, spot, needle) in &[
                    (501, 7756, (84_521, 146_372, -3_404), "Proof of Clan Alliance"),
                    (503, 7760, (80_036, 56_568, -1_557), "Pursuit of Clan Ambition"),
                ] {
                    let html = open_quest_dialog_at(&mut qr, npc_id, spot, qid, timeout)?;
                    if !html.contains(needle) || !html.contains(&format!("quest {qid} accept")) {
                        return Err(format!("clan_q{qid}_dialog_missing_expected_gate:{html}"));
                    }
                    qr.bypass(&format!("quest {qid} accept"))?;
                    qr.pump(Duration::from_millis(200));
                    if request_quest_list(&mut qr, timeout)?.contains(&qid) {
                        return Err(format!("clan_q{qid}_accepted_without_qualifying_clan"));
                    }
                }

                // Family 5 (second_prof): transfer to Warrior (class 1) at Temple Priest 7070, accept Q211 at Kash (7644).
                let _ = talk_to_npc_at(&mut qr, TEMPLE_PRIEST_DION.0, TEMPLE_PRIEST_DION.1, timeout)?;
                qr.bypass("change-class 1")?;
                qr.pump(Duration::from_millis(250));
                if read_char_class_id_ro(db_path, REG_CHAR)? != 1 {
                    return Err("failed_to_transfer_to_warrior_class_1_for_q211".to_string());
                }
                accept_and_abort_live_quest(&mut qr, 7644, (19_831, 144_514, -3_098), 211, &["start"], timeout)?;

                // Family 8 (third_profession Q1001): Lv 76 + Gladiator (class 2), accept via Temple Priest 7070,
                // verify DB state=started (client_journal=false), and abort cleanly.
                let _ = talk_to_npc_at(&mut qr, TEMPLE_PRIEST_DION.0, TEMPLE_PRIEST_DION.1, timeout)?;
                qr.bypass("change-class 2")?;
                qr.pump(Duration::from_millis(250));
                if read_char_class_id_ro(db_path, REG_CHAR)? != 2 {
                    return Err("failed_to_transfer_to_gladiator_class_2_for_q1001".to_string());
                }
                admin_set_level(&mut qr, 76, timeout)?;
                let _ = talk_to_npc_at(&mut qr, TEMPLE_PRIEST_DION.0, TEMPLE_PRIEST_DION.1, timeout)?;
                let seq_offer = qr.next_seq();
                qr.bypass("quest 1001 offer")?;
                let offer_pkt = qr
                    .wait_packet(seq_offer, timeout, |p| p.opcode == Some(0x0f))
                    .map_err(|e| format!("q1001 offer wait html: {e}"))?;
                let offer_html = decode_npc_html_message(&offer_pkt.body)
                    .map_err(|e| format!("decode q1001 offer html: {e}"))?
                    .html;
                let ev1001 = extract_quest_bypass_event(&offer_html, 1001, &["start"])
                    .ok_or_else(|| format!("q1001_offer_missing_start_link:{offer_html}"))?;
                qr.bypass(&format!("quest 1001 {ev1001}"))?;
                qr.pump(Duration::from_millis(250));
                let q1001_db = read_quest_state_ro(db_path, REG_CHAR, 1001)?;
                if !matches!(q1001_db.as_ref().map(|r| r.0.as_str()), Some("started")) {
                    return Err(format!("q1001_db_not_started_after_accept:{q1001_db:?}"));
                }
                qr.quest_abort(1001)?;
                qr.pump(Duration::from_millis(200));
                let q1001_after = read_quest_state_ro(db_path, REG_CHAR, 1001)?;
                if matches!(q1001_after.as_ref().map(|r| r.0.as_str()), Some("started")) {
                    return Err(format!("q1001_still_started_after_abort:{q1001_after:?}"));
                }
                Ok(())
            })();
            qr.logout_graceful(Duration::from_secs(2));
            if let Err(err) = pos_res {
                gaps.push(err);
            }
        }
        Err(e) => gaps.push(format!("quest_families_live_control_login_err:{e}")),
    }

    // 3. Structural playability & referential-integrity audit across all 9 quest families.
    let (templates, spawned) = load_npc_templates_and_spawns(data_dir).map_err(fail_msg)?;
    let item_ids = load_all_item_ids(data_dir).map_err(fail_msg)?;
    let registered_beg = l2_quest_core::beginner_defs::definitions();
    let registered_low = l2_quest_core::low_level_defs::definitions();
    let mut active_ids = BTreeSet::new();
    let mut disabled_leaks = Vec::new();
    let mut invalid_defs = Vec::new();

    for def in registered_beg.iter().chain(registered_low.iter()) {
        if let Err(err) = l2_quest_core::declarative::validate(def) {
            invalid_defs.push(format!("Q{}:validate:{err}", def.id));
        }
        if def.name.trim().is_empty() || def.stages.is_empty() {
            invalid_defs.push(format!("Q{}:empty_name_or_stages", def.id));
        }
        if !templates.contains(&def.start_npc) || !spawned.contains(&def.start_npc) {
            invalid_defs.push(format!("Q{}:start_npc_{}_missing_or_unspawned", def.id, def.start_npc));
        }
        if l2_quest_core::registry::disabled_reason(def.id).is_none() {
            active_ids.insert(def.id);
        }
    }
    for qid in l2_quest_core::scripted::all_ids() {
        if l2_quest_core::registry::disabled_reason(qid).is_some() {
            continue;
        }
        match l2_quest_core::scripted::meta(qid) {
            Some(m) if !m.name.trim().is_empty() && !m.npcs.is_empty() => {
                if !m.npcs.iter().any(|nid| templates.contains(nid)) {
                    invalid_defs.push(format!("scripted_Q{qid}:no_npc_in_templates"));
                }
                active_ids.insert(qid);
            }
            _ => invalid_defs.push(format!("scripted_Q{qid}:missing_meta_or_npcs")),
        }
    }
    for qid in l2_quest_core::mid_quest::all_ids() {
        if l2_quest_core::registry::disabled_reason(qid).is_some() {
            continue;
        }
        match l2_quest_core::mid_quest::meta(qid) {
            Some(m) if !m.name.trim().is_empty() && !m.npcs.is_empty() => {
                if (600..=699).contains(&qid) {
                    for &npc_id in m.start_npcs {
                        if !templates.contains(&npc_id) || !spawned.contains(&npc_id) {
                            invalid_defs.push(format!("mid_Q{qid}:start_npc_{npc_id}_missing_or_unspawned"));
                        }
                    }
                    for &npc_id in m.npcs {
                        if !templates.contains(&npc_id) || !spawned.contains(&npc_id) {
                            invalid_defs.push(format!("mid_Q{qid}:secondary_npc_{npc_id}_missing_or_unspawned"));
                        }
                    }
                    for &iid in m.quest_items {
                        if !item_ids.contains(&iid) {
                            invalid_defs.push(format!("mid_Q{qid}:quest_item_{iid}_missing"));
                        }
                    }
                    if !m.kill_npcs.is_empty() && !m.kill_npcs.iter().any(|nid| spawned.contains(nid)) {
                        invalid_defs.push(format!("mid_Q{qid}:no_kill_npc_spawned"));
                    }
                } else if !m.npcs.iter().any(|nid| templates.contains(nid) || (8095..=8125).contains(nid)) {
                    invalid_defs.push(format!("mid_Q{qid}:no_npc_in_templates"));
                }
                active_ids.insert(qid);
            }
            _ => invalid_defs.push(format!("mid_Q{qid}:missing_meta_or_npcs")),
        }
    }
    for qid in l2_quest_core::second_prof::all_ids() {
        if l2_quest_core::registry::disabled_reason(qid).is_some() {
            continue;
        }
        match l2_quest_core::second_prof::meta(qid) {
            Some(m) if !m.name.trim().is_empty() && !m.npcs.is_empty() => {
                if !m.npcs.iter().any(|nid| templates.contains(nid)) {
                    invalid_defs.push(format!("second_prof_Q{qid}:no_npc_in_templates"));
                }
                active_ids.insert(qid);
            }
            _ => invalid_defs.push(format!("second_prof_Q{qid}:missing_meta_or_npcs")),
        }
    }
    for ch in l2_quest_core::forest_watch::CHAPTERS {
        if l2_quest_core::registry::disabled_reason(ch.id).is_none() {
            if ch.name.trim().is_empty() || ch.stages.is_empty() {
                invalid_defs.push(format!("forest_Q{}:empty_name_or_stages", ch.id));
            } else if !templates.contains(&ch.start_npc) || !spawned.contains(&ch.start_npc) {
                invalid_defs.push(format!("forest_Q{}:start_npc_{}_missing_or_unspawned", ch.id, ch.start_npc));
            } else {
                active_ids.insert(ch.id);
            }
        }
    }
    // Validate recipe contracts against data/Recipes/c4_high_grade_recipe_quests.json instead of blind IDs.
    let recipe_path = data_dir.join("Recipes/c4_high_grade_recipe_quests.json");
    let recipe_raw = fs::read_to_string(&recipe_path).map_err(|e| fail_msg(format!("read {}: {e}", recipe_path.display())))?;
    let recipe_arr: Value = serde_json::from_str(&recipe_raw).map_err(|e| fail_msg(format!("parse {}: {e}", recipe_path.display())))?;
    let recipe_by_src: BTreeMap<i32, &Value> = recipe_arr
        .as_array()
        .ok_or_else(|| fail_msg("c4_high_grade_recipe_quests.json must be array"))?
        .iter()
        .filter_map(|v| {
            let sid = v.get("quest").and_then(Value::as_i64).and_then(|x| i32::try_from(x).ok())?;
            Some((sid, v))
        })
        .collect();
    for &(contract_id, src_id) in &[
        (1007, 358),
        (1008, 372),
        (1009, 375),
        (1010, 617),
        (1011, 619),
        (1012, 376),
        (1013, 377),
    ] {
        match recipe_by_src.get(&src_id) {
            Some(entry)
                if !entry.get("name").and_then(Value::as_str).unwrap_or("").trim().is_empty()
                    && entry.get("minLevel").and_then(Value::as_i64).unwrap_or(0) > 0
                    && entry.get("exchanges").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) =>
            {
                if l2_quest_core::registry::disabled_reason(contract_id).is_none() {
                    active_ids.insert(contract_id);
                }
            }
            _ => invalid_defs.push(format!("recipe_Q{contract_id}:invalid_or_missing_src_{src_id}")),
        }
    }
    if l2_quest_core::third_profession::ROUTES.is_empty()
        || l2_quest_core::third_profession::ASSIGNMENTS.is_empty()
        || l2_quest_core::third_profession::kill_npcs().is_empty()
        || l2_quest_core::third_profession::MIN_LEVEL != 76
    {
        invalid_defs.push("third_prof_Q1001:incomplete_routes_or_assignments".to_string());
    } else {
        active_ids.insert(l2_quest_core::third_profession::QUEST_ID);
    }
    for &(clan_qid, start_npc) in &[(501, 7756), (503, 7760)] {
        if !templates.contains(&start_npc) || !spawned.contains(&start_npc) {
            invalid_defs.push(format!("clan_Q{clan_qid}:start_npc_{start_npc}_missing_or_unspawned"));
        } else {
            active_ids.insert(clan_qid);
        }
    }

    for &(dis_id, _) in l2_quest_core::registry::DISABLED_QUEST_REASONS {
        if active_ids.contains(&dis_id) {
            disabled_leaks.push(dis_id);
        }
    }
    if !disabled_leaks.is_empty() {
        gaps.push(format!("disabled_quests_registered:{disabled_leaks:?}"));
    }
    if !invalid_defs.is_empty() {
        gaps.push(format!("invalid_quest_defs:{}", invalid_defs.join(",")));
    }

    let series_600: Vec<i32> = active_ids
        .iter()
        .copied()
        .filter(|id| (600..=699).contains(id))
        .collect();
    if active_ids.len() < 100 {
        gaps.push(format!("active_quests={} < 100", active_ids.len()));
    }
    if series_600.len() < 10 {
        gaps.push(format!(
            "series_600_699_count={} < 10 (vanilla C4 has 34; active={series_600:?})",
            series_600.len()
        ));
    }
    if !gaps.is_empty() {
        return Err(fail_ev(
            format!(
                "C4 quest registry incomplete or unplayable (active={}, 600_series={})",
                active_ids.len(),
                series_600.len()
            ),
            gaps.join("; "),
        ));
    }
    Ok(format!(
        "quest registry validated {} active quests across 9 families ({} 600-699 quests), live TCP accept/abort across all 9 families + all 10 600-series quests, and Q99999/Q11 negative controls",
        active_ids.len(),
        series_600.len()
    ))
}

fn check_d6_quest_playthroughs_e2e(
    game_port: u16,
    db_path: &Path,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    const Q_ACC: &str = "headless_q1";
    const Q_CHAR: &str = "HeadlessQuest1";
    const ALSHUPES_ID: i32 = 7222;
    const ALSHUPES_SPOT: (i32, i32, i32) = (45_859, 50_827, -3_058);
    const Q261_SPIDER_LEG: i32 = 1087;
    const Q261_SPIDER_SPOTS: &[(i32, (i32, i32, i32))] = &[
        (308, (11_150, 56_049, -3_744)),
        (308, (6_566, 59_847, -3_700)),
        (466, (3_184, 62_308, -3_824)),
        (460, (9_730, 49_233, -3_784)),
        (466, (4_753, 81_796, -3_664)),
    ];
    const BIOTIN_ID: i32 = 7031;
    const BIOTIN_SPOT: (i32, i32, i32) = (-84_516, 245_449, -3_714);
    const NERKAS_ID: i32 = 5016;
    const NERKAS_SPOT: (i32, i32, i32) = (46_828, 246_674, -6_672);
    const Q158_CLAY_TABLET: i32 = 1025;
    const SCROLL_EAD: i32 = 956;

    let (mut c, ui0) = login_or_create_char(game_port, Q_ACC, Q_CHAR, 0, timeout).map_err(fail_msg)?;
    let actor_id = ui0.actor_id;
    let res = (|| -> Result<String, (String, Option<String>)> {
        admin_give_adena(&mut c, Q_CHAR, 10_000_000, timeout).map_err(fail_msg)?;
        let inv_w = admin_shop_buy(&mut c, "weapon-none", 68, 1, timeout).map_err(fail_msg)?;
        let falchion = inv_w
            .iter()
            .find(|it| it.item_id == 68)
            .ok_or_else(|| fail_msg("missing Falchion (68) after admin-shop buy"))?;
        c.use_item(falchion.object_id).map_err(fail_msg)?;
        c.pump(Duration::from_millis(120));
        let _ = admin_shop_buy(&mut c, "supply-soulshots", 1835, 300, timeout).map_err(fail_msg)?;
        c.auto_soulshot(1835, true).map_err(fail_msg)?;
        c.pump(Duration::from_millis(120));
        let mut excluded = HashSet::new();

        // === Playthrough 1: Q261 Collector's Dream (declarative, repeatable, Adena + EXP) ===
        // Neg 1: below min_level (Lv 10 < 15) must not accept Q261.
        admin_set_level(&mut c, 10, timeout).map_err(fail_msg)?;
        let _ = open_quest_dialog_at(&mut c, ALSHUPES_ID, ALSHUPES_SPOT, 261, timeout).map_err(fail_msg)?;
        c.bypass("quest 261 start").map_err(fail_msg)?;
        c.pump(Duration::from_millis(200));
        if request_quest_list(&mut c, timeout).map_err(fail_msg)?.contains(&261) {
            return Err(fail_msg("Q261 accepted below min_level 15 (at Lv 10)"));
        }

        // Neg 2: Lv 15 at wrong NPC (Biotin 7031) must not accept Q261.
        admin_set_level(&mut c, 15, timeout).map_err(fail_msg)?;
        let _ = talk_to_npc_at(&mut c, BIOTIN_ID, BIOTIN_SPOT, timeout).map_err(fail_msg)?;
        c.bypass("quest 261 start").map_err(fail_msg)?;
        c.pump(Duration::from_millis(200));
        if request_quest_list(&mut c, timeout).map_err(fail_msg)?.contains(&261) {
            return Err(fail_msg("Q261 accepted via wrong NPC Biotin (7031)"));
        }

        // Neg 3: killing a live spider BEFORE accepting Q261 must drop 0 Giant Spider Legs (1087).
        admin_full_buff(&mut c, timeout).map_err(fail_msg)?;
        let _ = kill_live_mob_at_spots(&mut c, actor_id, Q261_SPIDER_SPOTS, &mut excluded, 35, timeout)
            .map_err(|e| fail_ev("Q261 pre-accept spider kill failed", e))?;
        let pre_legs = read_item_amount_ro(db_path, Q_CHAR, Q261_SPIDER_LEG).map_err(fail_msg)?;
        if pre_legs != 0 {
            return Err(fail_ev("Q261 dropped quest item before quest accepted", format!("legs={pre_legs}")));
        }

        // Accept Q261 via real NPC dialog bypass link.
        let q261_html = open_quest_dialog_at(&mut c, ALSHUPES_ID, ALSHUPES_SPOT, 261, timeout).map_err(fail_msg)?;
        let start_ev = extract_quest_bypass_event(&q261_html, 261, &["start"])
            .ok_or_else(|| fail_ev("Q261 dialog missing start bypass", q261_html.clone()))?;
        c.bypass(&format!("quest 261 {start_ev}")).map_err(fail_msg)?;
        c.pump(Duration::from_millis(250));
        if !request_quest_list(&mut c, timeout).map_err(fail_msg)?.contains(&261) {
            return Err(fail_msg("Q261 not in QuestList (0x80) after accept"));
        }
        let q261_db = read_quest_state_ro(db_path, Q_CHAR, 261).map_err(fail_msg)?;
        if !matches!(q261_db.as_ref().map(|r| r.0.as_str()), Some("started")) {
            return Err(fail_ev("Q261 DB state not 'started' after accept", format!("{q261_db:?}")));
        }

        // Neg 4: turning in with 0/8 Giant Spider Legs must grant no reward and keep Q261 active.
        let adena_early = read_char_adena_ro(db_path, Q_CHAR).map_err(fail_msg)?;
        let exp_early = read_char_ro(db_path, Q_CHAR).map_err(fail_msg)?.exp;
        let _ = open_quest_dialog_at(&mut c, ALSHUPES_ID, ALSHUPES_SPOT, 261, timeout).map_err(fail_msg)?;
        c.bypass("quest 261 complete").map_err(fail_msg)?;
        c.pump(Duration::from_millis(200));
        if !request_quest_list(&mut c, timeout).map_err(fail_msg)?.contains(&261) {
            return Err(fail_msg("Q261 cleared prematurely with 0/8 Spider Legs"));
        }
        if read_char_adena_ro(db_path, Q_CHAR).map_err(fail_msg)? != adena_early
            || read_char_ro(db_path, Q_CHAR).map_err(fail_msg)?.exp != exp_early
        {
            return Err(fail_msg("Q261 awarded Adena/EXP with 0/8 Spider Legs"));
        }

        // Kill live spiders until 8/8 Giant Spider Legs (1087) drop.
        let mut spider_kills = 0u32;
        while read_item_amount_ro(db_path, Q_CHAR, Q261_SPIDER_LEG).map_err(fail_msg)? < 8 {
            if spider_kills >= 12 {
                let legs = read_item_amount_ro(db_path, Q_CHAR, Q261_SPIDER_LEG).map_err(fail_msg)?;
                return Err(fail_ev("Q261 failed to collect 8 Spider Legs within 12 kills", format!("legs={legs}")));
            }
            let _ = kill_live_mob_at_spots(&mut c, actor_id, Q261_SPIDER_SPOTS, &mut excluded, 35, timeout)
                .map_err(|e| fail_ev(format!("Q261 spider kill #{} failed", spider_kills + 1), e))?;
            spider_kills += 1;
        }

        // Snapshot Adena & EXP right before talking to Alshupes (StageType::Complete auto-turns in on talk).
        let adena_before = read_char_adena_ro(db_path, Q_CHAR).map_err(fail_msg)?;
        let exp_before = read_char_ro(db_path, Q_CHAR).map_err(fail_msg)?.exp;
        let turnin_html = open_quest_dialog_at(&mut c, ALSHUPES_ID, ALSHUPES_SPOT, 261, timeout).map_err(fail_msg)?;
        c.pump(Duration::from_millis(250));

        let legs_after = read_item_amount_ro(db_path, Q_CHAR, Q261_SPIDER_LEG).map_err(fail_msg)?;
        let adena_delta = read_char_adena_ro(db_path, Q_CHAR).map_err(fail_msg)? - adena_before;
        let exp_delta = read_char_ro(db_path, Q_CHAR).map_err(fail_msg)?.exp - exp_before;
        let q261_list_after = request_quest_list(&mut c, timeout).map_err(fail_msg)?;
        if !turnin_html.contains("Your task is complete")
            || legs_after != 0
            || adena_delta != 1000
            || exp_delta != 2000
            || q261_list_after.contains(&261)
        {
            return Err(fail_ev(
                "Q261 turn-in reward or state mismatch",
                format!(
                    "legs_after={legs_after}, adena_delta={adena_delta}, exp_delta={exp_delta}, in_list={}, html={turnin_html}",
                    q261_list_after.contains(&261)
                ),
            ));
        }

        // === Playthrough 2: Q158 Seed of Evil (scripted, one-time, item reward 956 + completed lockout) ===
        // Neg 5: Lv 20 (< 21) at Biotin must neither offer start link nor accept Q158.
        admin_set_level(&mut c, 20, timeout).map_err(fail_msg)?;
        let q158_low_html = open_quest_dialog_at(&mut c, BIOTIN_ID, BIOTIN_SPOT, 158, timeout).map_err(fail_msg)?;
        if q158_low_html.contains("quest 158 start") {
            return Err(fail_ev("Q158 offered Accept below min_level 21", q158_low_html));
        }
        c.bypass("quest 158 start").map_err(fail_msg)?;
        c.pump(Duration::from_millis(200));
        if request_quest_list(&mut c, timeout).map_err(fail_msg)?.contains(&158) {
            return Err(fail_msg("Q158 accepted below min_level 21 (at Lv 20)"));
        }

        // Upgrade to Lv 45 (Q158 has no max_level cap) with C-grade weapon (73) + soulshots (1464)
        // and full Brigandine/Elven gear + buffs so surrounding hostile Elven Ruins adds cannot cause a 50/50 death race.
        admin_set_level(&mut c, 45, timeout).map_err(fail_msg)?;
        for &(cat, item_id) in &[
            ("armor-d", 352),
            ("armor-d", 2378),
            ("armor-d", 2411),
            ("armor-d", 2425),
            ("armor-d", 2449),
            ("armor-d", 2493),
            ("armor-d", 850),
            ("armor-d", 881),
            ("armor-d", 913),
            ("weapon-c", 73),
        ] {
            let inv = admin_shop_buy(&mut c, cat, item_id, 1, timeout).map_err(fail_msg)?;
            if let Some(it) = inv.iter().find(|it| it.item_id == item_id) {
                c.use_item(it.object_id).map_err(fail_msg)?;
                c.pump(Duration::from_millis(80));
            }
        }
        let _ = admin_shop_buy(&mut c, "supply-soulshots", 1464, 200, timeout).map_err(fail_msg)?;
        c.auto_soulshot(1464, true).map_err(fail_msg)?;
        admin_full_buff(&mut c, timeout).map_err(fail_msg)?;

        let q158_html = open_quest_dialog_at(&mut c, BIOTIN_ID, BIOTIN_SPOT, 158, timeout).map_err(fail_msg)?;
        let q158_start_ev = extract_quest_bypass_event(&q158_html, 158, &["start"])
            .ok_or_else(|| fail_ev("Q158 dialog missing start bypass at Lv 45", q158_html.clone()))?;
        c.bypass(&format!("quest 158 {q158_start_ev}")).map_err(fail_msg)?;
        c.pump(Duration::from_millis(250));
        if !request_quest_list(&mut c, timeout).map_err(fail_msg)?.contains(&158) {
            return Err(fail_msg("Q158 not in QuestList (0x80) after accept"));
        }

        // Neg 6: talk to Biotin with 0 Clay Tablets (1025) must grant no reward and keep Q158 active.
        let _ = open_quest_dialog_at(&mut c, BIOTIN_ID, BIOTIN_SPOT, 158, timeout).map_err(fail_msg)?;
        if read_item_amount_ro(db_path, Q_CHAR, SCROLL_EAD).map_err(fail_msg)? != 0
            || !request_quest_list(&mut c, timeout).map_err(fail_msg)?.contains(&158)
        {
            return Err(fail_msg("Q158 completed or rewarded without Clay Tablet (1025)"));
        }

        // Kill live Nerkas (5016) for guaranteed Clay Tablet (1025).
        let _ = kill_live_mob_at_spots(&mut c, actor_id, &[(NERKAS_ID, NERKAS_SPOT)], &mut excluded, 45, timeout)
            .map_err(|e| fail_ev("Q158 Nerkas kill failed", e))?;
        let tablets = read_item_amount_ro(db_path, Q_CHAR, Q158_CLAY_TABLET).map_err(fail_msg)?;
        if tablets != 1 {
            return Err(fail_ev("Q158 Nerkas did not drop Clay Tablet (1025)", format!("tablets={tablets}")));
        }

        // Turn in Q158 at Biotin -> consumes 1025, grants 956, marks completed, removes from QuestList.
        let _ = open_quest_dialog_at(&mut c, BIOTIN_ID, BIOTIN_SPOT, 158, timeout).map_err(fail_msg)?;
        c.pump(Duration::from_millis(250));
        let tablets_after = read_item_amount_ro(db_path, Q_CHAR, Q158_CLAY_TABLET).map_err(fail_msg)?;
        let ead_after = read_item_amount_ro(db_path, Q_CHAR, SCROLL_EAD).map_err(fail_msg)?;
        let q158_db_after = read_quest_state_ro(db_path, Q_CHAR, 158).map_err(fail_msg)?;
        let q158_list_after = request_quest_list(&mut c, timeout).map_err(fail_msg)?;
        if tablets_after != 0
            || ead_after != 1
            || !matches!(q158_db_after.as_ref().map(|r| r.0.as_str()), Some("completed"))
            || q158_list_after.contains(&158)
        {
            return Err(fail_ev(
                "Q158 turn-in reward or completed state mismatch",
                format!(
                    "tablets_after={tablets_after}, ead_956={ead_after}, db={q158_db_after:?}, in_list={}",
                    q158_list_after.contains(&158)
                ),
            ));
        }

        // Neg 7: completed one-time Q158 must NOT offer Accept or allow bypass restart.
        let q158_done_html = open_quest_dialog_at(&mut c, BIOTIN_ID, BIOTIN_SPOT, 158, timeout).map_err(fail_msg)?;
        if q158_done_html.contains("quest 158 start") {
            return Err(fail_ev("Q158 offered Accept after completion", q158_done_html));
        }
        c.bypass("quest 158 start").map_err(fail_msg)?;
        c.pump(Duration::from_millis(200));
        let ead_replay = read_item_amount_ro(db_path, Q_CHAR, SCROLL_EAD).map_err(fail_msg)?;
        let q158_replay_list = request_quest_list(&mut c, timeout).map_err(fail_msg)?;
        if ead_replay != 1 || q158_replay_list.contains(&158) {
            return Err(fail_ev(
                "completed Q158 allowed replay",
                format!("ead_956={ead_replay}, in_list={}", q158_replay_list.contains(&158)),
            ));
        }

        Ok(format!(
            "live E2E quest playthroughs passed: Q261 ({spider_kills} spider kills -> 8x1087 -> +1000 adena, +2000 EXP, cleared) + Q158 (Nerkas -> 1x1025 -> 1x956, completed lockout); all 7 negative guards verified"
        ))
    })();
    c.logout_graceful(Duration::from_secs(3));
    res
}

fn read_item_amount_ro(db_path: &Path, char_name: &str, self_id: i32) -> Result<i64, String> {
    let conn = crate::oracles::open_db_readonly(db_path)?;
    conn.query_row(
        "SELECT COALESCE(SUM(i.amount), 0) FROM items i \
         JOIN characters c ON c.id = i.characterId \
         WHERE c.name = ?1 AND i.selfId = ?2 AND i.amount > 0",
        rusqlite::params![char_name, self_id],
        |r| r.get(0),
    )
    .map_err(|e| format!("read-only item amount '{char_name}' selfId={self_id}: {e}"))
}

fn check_4_12_consumable_skill_integrity(
    game_port: u16,
    c1: &mut C4WireClient,
    c2: &mut C4WireClient,
    db_path: &Path,
    data_dir: &Path,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut issues = Vec::new();
    // 1. Independent disk-JSON catalog check (stackable + consumable) + item->skill bindings
    // cross-checked against independent JS-generated skill-restore.json vectors & C4 constants.
    let mut disk_items: std::collections::BTreeMap<i32, (bool, bool)> = std::collections::BTreeMap::new();
    if let Ok(rd) = fs::read_dir(data_dir.join("Items/Others")) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("json")
                && let Ok(raw) = fs::read_to_string(&p)
                && let Ok(Value::Array(arr)) = serde_json::from_str(&raw)
            {
                for it in arr {
                    if let Some(id) = it.get("selfId").and_then(Value::as_i64).and_then(|v| i32::try_from(v).ok()) {
                        let stack = it.pointer("/etc/stackable").and_then(Value::as_bool).unwrap_or(false);
                        let cons = it.pointer("/etc/consumable").and_then(Value::as_bool).unwrap_or(false);
                        disk_items.insert(id, (stack, cons));
                    }
                }
            }
        }
    }
    for (item_id, label) in [
        (65, "red_potion"),
        (725, "healing_drug"),
        (MANA_DRUG_ID, "mana_drug"),
        (727, "healing_potion_727"),
        (MANA_POTION_ID, "mana_potion"),
        (HASTE_POTION_ID, "haste_potion"),
        (1060, "lesser_healing_potion"),
        (HEALING_POTION_ID, "healing_potion"),
        (1062, "greater_haste_potion"),
        (1374, "greater_haste_potion_1374"),
        (GREATER_HEALING_POTION_ID, "greater_healing_potion"),
        (5591, "cp_potion"),
        (5592, "greater_cp_potion"),
    ] {
        match disk_items.get(&item_id) {
            Some(&(true, true)) => {}
            Some(&(stack, cons)) => issues.push(format!("{label} ({item_id}) flags mismatch (stackable={stack}, consumable={cons})")),
            None => issues.push(format!("{label} ({item_id}) missing from data/Items/Others")),
        }
    }
    let mut disk_skills: std::collections::BTreeSet<i32> = std::collections::BTreeSet::new();
    if let Ok(raw) = fs::read_to_string(data_dir.join("Skills/Active/active.json"))
        && let Ok(Value::Array(arr)) = serde_json::from_str(&raw)
    {
        for sk in arr {
            if let Some(id) = sk.get("selfId").and_then(Value::as_i64).and_then(|v| i32::try_from(v).ok()) {
                disk_skills.insert(id);
            }
        }
    }
    for (sid, label) in [
        (2001, "red_potion_2001"),
        (2002, "healing_drug_2002"),
        (2003, "mana_drug_2003"),
        (2005, "mana_potion_2005"),
        (2011, "haste_potion_2011"),
        (2031, "lesser_healing_potion_2031"),
        (2032, "healing_potion_2032"),
        (2033, "greater_haste_potion_2033"),
        (2034, "greater_haste_potion_2034"),
        (2037, "greater_healing_potion_2037"),
        (2166, "cp_potion_2166"),
    ] {
        if !disk_skills.contains(&sid) {
            issues.push(format!("{label} ({sid}) missing from data/Skills/Active/active.json"));
        }
    }
    // Cross-check item->skill bindings against independent skill-restore.json vectors & C4 reference pairs.
    let mut vec_bindings: std::collections::BTreeMap<i32, (i32, i32, bool)> = std::collections::BTreeMap::new();
    if let Some(repo_root) = data_dir.parent()
        && let Ok(raw) = fs::read_to_string(repo_root.join("verification/c4/oracle-vectors/skill-restore.json"))
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
        && let Some(arr) = val.get("vectors").and_then(Value::as_array)
    {
        for v in arr {
            if let Some(id) = v.get("id").and_then(Value::as_str)
                && id.starts_with("item-skill-")
                && let Some(exp) = v.get("expected")
                && let (Some(iid), Some(sid), Some(lv), Some(cons)) = (
                    exp.get("selfId").and_then(Value::as_i64).and_then(|x| i32::try_from(x).ok()),
                    exp.get("skillId").and_then(Value::as_i64).and_then(|x| i32::try_from(x).ok()),
                    exp.get("level").and_then(Value::as_i64).and_then(|x| i32::try_from(x).ok()),
                    exp.get("consume").and_then(Value::as_bool),
                )
            {
                vec_bindings.insert(iid, (sid, lv, cons));
            }
        }
    }
    for iid in [65, 725, 726, 1060, 1061, 1062, 1539] {
        match vec_bindings.get(&iid) {
            Some(&(exp_sid, exp_lv, exp_cons)) => match l2_items_core::item_skills::resolve(iid) {
                Some(def) if def.skill_id == exp_sid && def.level == exp_lv && def.consume == exp_cons => {}
                Some(def) => issues.push(format!(
                    "item_skill_vector_mismatch({iid}): got {}:{}/consume={}, vector expects {exp_sid}:{exp_lv}/consume={exp_cons}",
                    def.skill_id, def.level, def.consume
                )),
                None => issues.push(format!("item_skill_vector_missing({iid})")),
            },
            None => issues.push(format!("skill_restore_vector_missing_item_skill_{iid}")),
        }
    }
    for (iid, exp_sid, exp_lv) in [
        (727, 2032, 1),
        (728, 2005, 1),
        (734, 2011, 1),
        (1374, 2034, 1),
        (5591, 2166, 1),
        (5592, 2166, 2),
    ] {
        match l2_items_core::item_skills::resolve(iid) {
            Some(def) if def.skill_id == exp_sid && def.level == exp_lv && def.consume => {}
            Some(def) => issues.push(format!(
                "item_skill_ref_mismatch({iid}): got {}:{}/consume={}, expected {exp_sid}:{exp_lv}/consume=true",
                def.skill_id, def.level, def.consume
            )),
            None => issues.push(format!("item_skill_ref_missing({iid})")),
        }
    }

    let c1_id = c1.actor_id().ok_or_else(|| fail_msg("missing c1 actor_id"))?;
    let c2_id = c2.actor_id().ok_or_else(|| fail_msg("missing c2 actor_id"))?;

    // 2. Live negative control: using non-consumable Adena (57) -> ActionFailed (0x25), zero stack loss.
    let adena_before = read_item_amount_ro(db_path, CHAR_1, 57).map_err(fail_msg)?;
    let seq_il = c1.next_seq();
    c1.send_raw(&[0x0f]).map_err(fail_msg)?; // RequestItemList
    if let Ok(il_pkt) = c1.wait_packet(seq_il, timeout, |p| p.opcode == Some(0x1b))
        && let Ok(il) = decode_items_list(&il_pkt.body)
        && let Some(adena_entry) = il.items.iter().find(|i| i.item_id == 57)
    {
        let seq_bad = c1.next_seq();
        c1.use_item(adena_entry.object_id).map_err(fail_msg)?;
        if c1.wait_packet(seq_bad, Duration::from_secs(2), |p| p.opcode == Some(0x25)).is_err() {
            issues.push("negative_use_adena_57_missing_action_failed_0x25".to_string());
        }
        let adena_after = read_item_amount_ro(db_path, CHAR_1, 57).map_err(fail_msg)?;
        if adena_after != adena_before {
            issues.push(format!("negative_use_adena_57_changed_stack({adena_before}->{adena_after})"));
        }
    } else {
        issues.push("negative_use_adena_57_could_not_locate_adena_object_id".to_string());
    }

    // 3. Live HP potion (1061 Healing Potion): buy from Helvetia (7081), legitimately damage c1 via PvP,
    // use 1061, assert MagicSkillUse(0x48, 2032), HoT HP increase in StatusUpdate(0x0e), and exact -1 stack.
    if let Err(e) = talk_to_npc_at(c1, MERCHANT_HELVETIA_ID, MERCHANT_HELVETIA_SPOT, timeout) {
        issues.push(format!("live_healing_potion_talk_7081_failed: {e}"));
    } else {
        let seq_list = c1.next_seq();
        c1.bypass("buy-shop npc").map_err(fail_msg)?;
        match c1.wait_packet(seq_list, timeout, |p| p.opcode == Some(0x11)) {
            Ok(pl_pkt) => match decode_purchase_list(&pl_pkt.body) {
                Ok(pl) if pl.entries.iter().any(|(id, _)| *id == HEALING_POTION_ID) => {
                    let seq_buy = c1.next_seq();
                    let mut buy = Vec::with_capacity(17);
                    buy.push(0x1f);
                    buy.extend_from_slice(&pl.list_id.to_le_bytes());
                    buy.extend_from_slice(&1i32.to_le_bytes());
                    buy.extend_from_slice(&HEALING_POTION_ID.to_le_bytes());
                    buy.extend_from_slice(&2i32.to_le_bytes());
                    c1.send_raw(&buy).map_err(fail_msg)?;
                    let _ = c1.wait_packet(seq_buy, timeout, |p| p.opcode == Some(0x1b));
                }
                Ok(_) => issues.push("live_helvetia_7081_shop_missing_healing_potion_1061".to_string()),
                Err(e) => issues.push(format!("live_helvetia_7081_decode_0x11_failed: {e}")),
            },
            Err(e) => issues.push(format!("live_helvetia_7081_wait_0x11_failed: {e}")),
        }
    }

    // Legitimately damage c1 below max_hp via D-armed Human Knight c2 (Lv35, self-buffs [45, 82, 112, 110])
    // against Lv20 c1 in open field, so CP+HP drain quickly and c2 has real self-cast MP spenders.
    admin_set_level(c1, 20, timeout).map_err(fail_msg)?;
    admin_set_level(c2, 20, timeout).map_err(fail_msg)?;
    c2.bypass("change-class 4").map_err(fail_msg)?;
    c2.pump(Duration::from_millis(200));
    admin_set_level(c2, 35, timeout).map_err(fail_msg)?;
    let _ = admin_give_adena(c2, CHAR_2, 100_000, timeout);
    if let Ok(inv_w) = admin_shop_buy(c2, "weapon-d", 129, 1, timeout)
        && let Some(w) = inv_w.iter().find(|i| i.item_id == 129)
    {
        let _ = c2.use_item(w.object_id);
        c2.pump(Duration::from_millis(120));
    }
    admin_teleport_and_appear(c1, OPEN_FIELD_SPOT.0, OPEN_FIELD_SPOT.1, OPEN_FIELD_SPOT.2, timeout).map_err(fail_msg)?;
    admin_teleport_and_appear(c2, OPEN_FIELD_SPOT.0 + 35, OPEN_FIELD_SPOT.1, OPEN_FIELD_SPOT.2, timeout).map_err(fail_msg)?;
    select_target(c2, c1_id, OPEN_FIELD_SPOT.0, OPEN_FIELD_SPOT.1, OPEN_FIELD_SPOT.2, timeout).map_err(fail_msg)?;
    let max_hp = latest_user_info_for(c1, c1_id, 0).map(|u| u.max_hp as u32).unwrap_or(1);
    let seq_hurt = c1.next_seq();
    let seq_hurt_c2 = c2.next_seq();
    let hurt_deadline = Instant::now() + Duration::from_secs(15);
    let mut c1_hp_damaged: Option<u32> = None;
    let _ = c2.attack(c1_id, OPEN_FIELD_SPOT.0, OPEN_FIELD_SPOT.1, OPEN_FIELD_SPOT.2, true);
    while Instant::now() < hurt_deadline {
        let _ = c1.poll_packet(Duration::from_millis(120));
        let _ = c2.poll_packet(Duration::from_millis(40));
        if let Some(hp) = c1.packets_from(seq_hurt)
            .filter(|p| p.opcode == Some(0x0e))
            .filter_map(|p| crate::wire_client::decode_status_update(&p.body).ok())
            .filter(|su| su.object_id == c1_id)
            .filter_map(|su| su.attrs.iter().find(|(a, _)| *a == 0x09).map(|(_, v)| *v))
            .last()
            && hp > 0 && hp + 40 < max_hp
        {
            c1_hp_damaged = Some(hp);
            break;
        }
    }
    let _ = crate::oracles::parity_helpers::stop_auto_attack(c2, (OPEN_FIELD_SPOT.0 + 35, OPEN_FIELD_SPOT.1, OPEN_FIELD_SPOT.2));
    // Immediately separate c2 before casting self-buffs so c1 is never killed.
    admin_teleport_and_appear(c2, OPEN_FIELD_SPOT.0 + 1200, OPEN_FIELD_SPOT.1, OPEN_FIELD_SPOT.2, timeout).map_err(fail_msg)?;
    if c1_hp_damaged.is_none() {
        let seen_hp: Vec<u32> = c1.packets_from(seq_hurt)
            .filter(|p| p.opcode == Some(0x0e))
            .filter_map(|p| crate::wire_client::decode_status_update(&p.body).ok())
            .filter(|su| su.object_id == c1_id)
            .filter_map(|su| su.attrs.iter().find(|(a, _)| *a == 0x09).map(|(_, v)| *v))
            .collect();
        let c2_ops: Vec<Option<u8>> = c2.packets_from(seq_hurt_c2).map(|p| p.opcode).collect();
        issues.push(format!("live_healing_potion_setup_failed_to_damage_c1(max_hp={max_hp}, seen_hp={seen_hp:?}, c2_ops={c2_ops:?})"));
    }

    // Drain c1's socket buffer after separation so hp_before_pot is never stale.
    c1.pump(Duration::from_millis(400));
    let hp_before_pot = latest_hp_mp_for(c1, c1_id, seq_hurt)
        .0
        .map(|v| v as u32)
        .or(c1_hp_damaged);
    let hp_pot_before = read_item_amount_ro(db_path, CHAR_1, HEALING_POTION_ID).map_err(fail_msg)?;
    let seq_il_hp = c1.next_seq();
    c1.send_raw(&[0x0f]).map_err(fail_msg)?;
    if let Ok(il_pkt) = c1.wait_packet(seq_il_hp, timeout, |p| p.opcode == Some(0x1b))
        && let Ok(il) = decode_items_list(&il_pkt.body)
        && let Some(pot) = il.items.iter().find(|i| i.item_id == HEALING_POTION_ID)
    {
        let seq_use = c1.next_seq();
        c1.use_item(pot.object_id).map_err(fail_msg)?;
        c1.pump(Duration::from_millis(2600));
        let msu_2032 = c1
            .packets_from(seq_use)
            .filter(|p| p.opcode == Some(0x48))
            .filter_map(|p| decode_magic_skill_use(&p.body).ok())
            .any(|m| m.skill_id == 2032);
        let eff_2032 = c1
            .packets_from(seq_use)
            .filter(|p| p.opcode == Some(0x7f))
            .filter_map(|p| decode_abnormal_status_entries(&p.body).ok())
            .any(|ents| ents.iter().any(|(sid, _, _)| *sid == 2032));
        if !msu_2032 {
            issues.push("live_use_healing_potion_1061_did_not_emit_0x48_skill_2032".to_string());
        }
        if !eff_2032 {
            issues.push("live_use_healing_potion_1061_missing_0x7f_effect_2032".to_string());
        }
        let hp_pot_after = read_item_amount_ro(db_path, CHAR_1, HEALING_POTION_ID).map_err(fail_msg)?;
        if hp_pot_after != hp_pot_before - 1 {
            issues.push(format!("live_healing_potion_1061_stack_mismatch({hp_pot_before}->{hp_pot_after})"));
        }
        let wire_pot_amt = c1.packets_from(seq_use)
            .filter(|p| p.opcode == Some(0x1b))
            .filter_map(|p| decode_items_list(&p.body).ok())
            .last()
            .and_then(|inv| inv.items.iter().find(|i| i.item_id == HEALING_POTION_ID).map(|i| i64::from(i.amount)));
        if wire_pot_amt != Some(hp_pot_after) {
            issues.push(format!("live_healing_potion_1061_wire_count_mismatch(wire={wire_pot_amt:?}, db={hp_pot_after})"));
        }
        let hp_after_pot = c1.packets_from(seq_use)
            .filter(|p| p.opcode == Some(0x0e))
            .filter_map(|p| crate::wire_client::decode_status_update(&p.body).ok())
            .filter(|su| su.object_id == c1_id)
            .filter_map(|su| su.attrs.iter().find(|(a, _)| *a == 0x09).map(|(_, v)| *v))
            .max();
        if hp_before_pot.zip(hp_after_pot).is_none_or(|(b, a)| a < b.saturating_add(35).min(max_hp)) {
            issues.push(format!("live_healing_potion_1061_hp_gain_too_low({hp_before_pot:?}->{hp_after_pot:?}, max_hp={max_hp})"));
        }
    } else {
        issues.push("live_healing_potion_1061_missing_from_inventory".to_string());
    }

    // 4. Live Mana Potion (728 -> 2005 instant +400 MP + max_mp clamp), phase-locked Mana Drug (726 -> 2003 manaHot tick #1 at 5000ms),
    //    and Greater Haste Potion (1062 -> 2033 +33 runSpd via move_speed_mul).
    // Use a fresh Lv60 Human Bishop (class 16, max_mp > 1200) for Mana Potion & Mana Drug so +400 MP is strictly verifiable without clamping.
    let (mut bishop, _b_ui) = login_or_create_char(game_port, "headless_mp", "HeadlessMp", 10, timeout).map_err(fail_msg)?;
    let bishop_id = bishop.actor_id().ok_or_else(|| fail_msg("missing bishop actor_id"))?;
    admin_set_level(&mut bishop, 20, timeout).map_err(fail_msg)?;
    bishop.bypass("change-class 15").map_err(fail_msg)?;
    bishop.pump(Duration::from_millis(200));
    admin_set_level(&mut bishop, 40, timeout).map_err(fail_msg)?;
    bishop.bypass("change-class 16").map_err(fail_msg)?;
    bishop.pump(Duration::from_millis(200));
    admin_set_level(&mut bishop, 70, timeout).map_err(fail_msg)?;
    admin_give_adena(&mut bishop, "HeadlessMp", 50_000, timeout).map_err(fail_msg)?;
    admin_teleport_and_appear(&mut bishop, OPEN_FIELD_SPOT.0 + 1400, OPEN_FIELD_SPOT.1, OPEN_FIELD_SPOT.2, timeout).map_err(fail_msg)?;
    select_target(&mut bishop, bishop_id, OPEN_FIELD_SPOT.0 + 1400, OPEN_FIELD_SPOT.1, OPEN_FIELD_SPOT.2, timeout).map_err(fail_msg)?;
    let bishop_max_mp = latest_user_info_for(&bishop, bishop_id, 0).map(|u| u.max_mp as u32).unwrap_or(0);
    if bishop_max_mp < 600 {
        issues.push(format!("live_bishop_max_mp_too_low({bishop_max_mp} < 600)"));
    }
    let drain_bishop_mp = |cli: &mut C4WireClient, min_missing: u32| -> Option<u32> {
        let mut cur = latest_hp_mp_for(cli, bishop_id, 0).1;
        // Lv70 Bishop self-casts (targeting self): Prayer 1307 (pLevel 66), Greater Battle Heal 1218,
        // Greater Heal 1217, Vitalize 1020, Battle Heal 1015.
        for (sid, wait_ms) in [
            (1307, 4600),
            (1218, 2800),
            (1217, 5400),
            (1218, 2800),
            (1020, 5400),
            (1015, 2800),
        ] {
            if cur.is_some_and(|v| v.saturating_add(min_missing) <= bishop_max_mp) {
                break;
            }
            let seq_s = cli.next_seq();
            let _ = cli.skill_use(sid, false, false);
            cli.pump(Duration::from_millis(wait_ms));
            if let Some(mp) = latest_hp_mp_for(cli, bishop_id, seq_s).1 {
                cur = Some(mp);
            }
        }
        cur
    };
    let inv_mp = admin_shop_buy(&mut bishop, "supply-potions", MANA_POTION_ID, 3, timeout).map_err(fail_msg)?;
    let inv_md = admin_shop_buy(&mut bishop, "supply-potions", MANA_DRUG_ID, 2, timeout).map_err(fail_msg)?;
    let mut mp_objs: Vec<i32> = inv_mp.into_iter().filter(|i| i.item_id == MANA_POTION_ID).map(|i| i.object_id).collect();
    let mp_obj_1 = mp_objs.pop();
    let inv_hs = admin_shop_buy(c2, "supply-potions", 1062, 2, timeout).map_err(fail_msg)?;

    // 4a. Mana Potion (728 -> 2005 instant +400 MP + <= max_mp clamp), run BEFORE Mana Drug so manaHot 2003 is inactive.
    let mp_before = drain_bishop_mp(&mut bishop, 450);
    if mp_before.is_none_or(|cur| cur.saturating_add(450) > bishop_max_mp) {
        issues.push(format!("live_mana_potion_728_setup_mp_not_drained_450(mp={mp_before:?}, max_mp={bishop_max_mp})"));
    } else if let Some(mp_item_id) = mp_obj_1 {
        let mp_pot_db0 = read_item_amount_ro(db_path, "HeadlessMp", MANA_POTION_ID).map_err(fail_msg)?;
        let seq_mp = bishop.next_seq();
        bishop.use_item(mp_item_id).map_err(fail_msg)?;
        bishop.pump(Duration::from_millis(400));
        let msu_2005 = bishop.packets_from(seq_mp).filter(|p| p.opcode == Some(0x48)).filter_map(|p| decode_magic_skill_use(&p.body).ok()).any(|m| m.skill_id == 2005);
        let mp_after = bishop.packets_from(seq_mp).filter(|p| p.opcode == Some(0x0e)).filter_map(|p| crate::wire_client::decode_status_update(&p.body).ok()).filter(|su| su.object_id == bishop_id).filter_map(|su| su.attrs.iter().find(|(a, _)| *a == 0x0b).map(|(_, v)| *v)).max();
        let mp_pot_db1 = read_item_amount_ro(db_path, "HeadlessMp", MANA_POTION_ID).map_err(fail_msg)?;
        if !msu_2005 { issues.push("live_mana_potion_728_missing_0x48_skill_2005".to_string()); }
        if mp_pot_db1 != mp_pot_db0 - 1 { issues.push(format!("live_mana_potion_728_stack_mismatch({mp_pot_db0}->{mp_pot_db1})")); }
        let b = mp_before.unwrap_or(0);
        if mp_after.is_none_or(|a| a < b.saturating_add(395) || a > b.saturating_add(425) || a > bishop_max_mp) {
            issues.push(format!("live_mana_potion_728_mp_gain_out_of_band({b}->{mp_after:?}, want +[395..=425], max_mp={bishop_max_mp})"));
        }
        // Verify upper-bound clamp <= max_mp when near full MP.
        if let Some(cur_mp) = mp_after
            && cur_mp.saturating_add(400) > bishop_max_mp
        {
            let seq_clamp = bishop.next_seq();
            bishop.use_item(mp_item_id).map_err(fail_msg)?;
            bishop.pump(Duration::from_millis(400));
            let mp_clamped = bishop.packets_from(seq_clamp).filter(|p| p.opcode == Some(0x0e)).filter_map(|p| crate::wire_client::decode_status_update(&p.body).ok()).filter(|su| su.object_id == bishop_id).filter_map(|su| su.attrs.iter().find(|(a, _)| *a == 0x0b).map(|(_, v)| *v)).max();
            if mp_clamped != Some(bishop_max_mp) {
                issues.push(format!("live_mana_potion_728_clamp_mismatch({cur_mp}->{mp_clamped:?}, max_mp={bishop_max_mp})"));
            }
        }
    } else {
        issues.push("live_mana_potion_728_missing_from_inventory".to_string());
    }

    // 4b. Mana Drug (726 -> 2003 manaHot: interval=5000ms, amount=1.5), phase-locked to passive 3s regen pulse.
    let md_mp_before = drain_bishop_mp(&mut bishop, 120);
    if md_mp_before.is_none_or(|cur| cur.saturating_add(100) > bishop_max_mp) {
        issues.push(format!("live_mana_drug_726_setup_mp_not_drained(mp={md_mp_before:?}, max_mp={bishop_max_mp})"));
    } else if let Some(md_item) = inv_md.iter().find(|i| i.item_id == MANA_DRUG_ID) {
        // Phase-lock `t0` to a passive 3s regen StatusUpdate (0x0e) so the next passive pulses land near t0+3000ms and t0+6000ms.
        let seq_sync = bishop.next_seq();
        let sync_ok = bishop.wait_packet(seq_sync, Duration::from_secs(4), |p| {
            p.opcode == Some(0x0e)
                && crate::wire_client::decode_status_update(&p.body)
                    .is_ok_and(|su| su.object_id == bishop_id && su.attrs.iter().any(|(a, _)| *a == 0x0b))
        }).is_ok();
        let t0 = Instant::now();
        let md_db0 = read_item_amount_ro(db_path, "HeadlessMp", MANA_DRUG_ID).map_err(fail_msg)?;
        let seq_md = bishop.next_seq();
        bishop.use_item(md_item.object_id).map_err(fail_msg)?;
        let t_use = Instant::now();
        let mut cursor = seq_md;
        let mut mp_timeline: Vec<(u128, u32)> = Vec::new();
        let end_at = t0 + Duration::from_millis(5700);
        while Instant::now() < end_at {
            let _ = bishop.poll_packet(Duration::from_millis(80));
            for p in bishop.packets_from(cursor) {
                cursor = p.seq.saturating_add(1);
                if p.opcode == Some(0x0e)
                    && let Ok(su) = crate::wire_client::decode_status_update(&p.body)
                    && su.object_id == bishop_id
                    && let Some((_, v)) = su.attrs.iter().find(|(a, _)| *a == 0x0b)
                {
                    mp_timeline.push((t_use.elapsed().as_millis(), *v));
                }
            }
        }
        let msu_2003 = bishop.packets_from(seq_md).filter(|p| p.opcode == Some(0x48)).filter_map(|p| decode_magic_skill_use(&p.body).ok()).any(|m| m.skill_id == 2003);
        let eff_2003 = bishop.packets_from(seq_md).filter(|p| p.opcode == Some(0x7f)).filter_map(|p| decode_abnormal_status_entries(&p.body).ok()).any(|ents| ents.iter().any(|(sid, _, _)| *sid == 2003));
        let md_db1 = read_item_amount_ro(db_path, "HeadlessMp", MANA_DRUG_ID).map_err(fail_msg)?;
        let prev_mp_before_tick = mp_timeline.iter().filter(|(ms, _)| *ms < 4500).map(|(_, v)| *v).last().or(md_mp_before);
        let manahot_tick_seen = mp_timeline
            .iter()
            .any(|(ms, v)| (4500..=5650).contains(ms) && prev_mp_before_tick.is_some_and(|p| *v > p));
        if !sync_ok { issues.push("live_mana_drug_726_failed_to_sync_passive_regen_phase".to_string()); }
        if !msu_2003 { issues.push("live_mana_drug_726_missing_0x48_skill_2003".to_string()); }
        if !eff_2003 { issues.push("live_mana_drug_726_missing_0x7f_effect_2003".to_string()); }
        if md_db1 != md_db0 - 1 { issues.push(format!("live_mana_drug_726_stack_mismatch({md_db0}->{md_db1})")); }
        if !manahot_tick_seen {
            issues.push(format!("live_mana_drug_726_no_manahot_tick_in_4500_5650ms(timeline={mp_timeline:?}, prev={prev_mp_before_tick:?})"));
        }
    } else {
        issues.push("live_mana_drug_726_missing_from_inventory".to_string());
    }
    bishop.logout_graceful(Duration::from_secs(2));

    // 4c. Greater Haste Potion (1062 -> 2033 +33 runSpd; C4 sends boost via UserInfo.move_speed_mul).
    if let Some(hs_item) = inv_hs.iter().find(|i| i.item_id == 1062) {
        let hs_db0 = read_item_amount_ro(db_path, CHAR_2, 1062).map_err(fail_msg)?;
        let mul_before = latest_user_info_for(c2, c2_id, 0).map(|u| u.move_speed_mul).unwrap_or(1.0);
        let seq_hs = c2.next_seq();
        c2.use_item(hs_item.object_id).map_err(fail_msg)?;
        c2.pump(Duration::from_millis(400));
        let msu_2033 = c2.packets_from(seq_hs).filter(|p| p.opcode == Some(0x48)).filter_map(|p| decode_magic_skill_use(&p.body).ok()).any(|m| m.skill_id == 2033);
        let eff_2033 = c2.packets_from(seq_hs).filter(|p| p.opcode == Some(0x7f)).filter_map(|p| decode_abnormal_status_entries(&p.body).ok()).any(|ents| ents.iter().any(|(sid, _, _)| *sid == 2033));
        let mul_after = latest_user_info_for(c2, c2_id, seq_hs).map(|u| u.move_speed_mul).unwrap_or(0.0);
        let hs_db1 = read_item_amount_ro(db_path, CHAR_2, 1062).map_err(fail_msg)?;
        if !msu_2033 { issues.push("live_haste_potion_1062_missing_0x48_skill_2033".to_string()); }
        if !eff_2033 { issues.push("live_haste_potion_1062_missing_0x7f_effect_2033".to_string()); }
        if mul_after <= mul_before + 0.15 { issues.push(format!("live_haste_potion_1062_move_speed_mul_unchanged({mul_before:.3}->{mul_after:.3})")); }
        if hs_db1 != hs_db0 - 1 { issues.push(format!("live_haste_potion_1062_stack_mismatch({hs_db0}->{hs_db1})")); }
    } else {
        issues.push("live_haste_potion_1062_missing_from_inventory".to_string());
    }

    if !issues.is_empty() {
        return Err(fail_ev(
            "consumable item skill discrepancies (live + catalog)",
            issues.join("; "),
        ));
    }
    Ok("consumable disk catalog + live HP (1061), Mana Drug (726), Mana Potion (728 +400), Haste Potion (1062 +33 runSpd), exact stack decrements, and Adena (57) negative control verified".to_string())
}

fn check_4_13_skill_books_and_catalog(
    game_port: u16,
    c1: &mut C4WireClient,
    db_path: &Path,
    data_dir: &Path,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    let books_path = data_dir.join("Skills/c4-skill-books.json");
    let raw = fs::read_to_string(&books_path).map_err(|e| fail_msg(format!("read books: {e}")))?;
    let val: Value = serde_json::from_str(&raw).map_err(|e| fail_msg(format!("parse books: {e}")))?;
    let book_pairs = val
        .get("skills")
        .and_then(Value::as_array)
        .ok_or_else(|| fail_msg("c4-skill-books.json missing skills array"))?;
    let book_count = book_pairs.len();
    if book_count < 200 {
        gaps.push(format!("c4-skill-books.json count too small: {book_count}"));
    }

    // Live negative control: RequestAcquireSkill (0x6c) for spellbook skill without book must not grant skill.
    let seq_acq = c1.next_seq();
    c1.acquire_skill(10, 1, 0).map_err(fail_msg)?; // Summon Storm Cubic requires book 3039
    c1.pump(Duration::from_millis(300));
    let acq_handled = c1.packets_from(seq_acq).any(|p| p.opcode == Some(0x58) || p.opcode == Some(0x64));
    let skill_10_granted = c1
        .packets_from(seq_acq)
        .filter(|p| p.opcode == Some(0x58))
        .filter_map(|p| decode_skills_list(&p.body).ok())
        .any(|sl| sl.skills.iter().any(|s| s.id == 10));
    if !acq_handled {
        gaps.push("request_acquire_skill_0x6c_unhandled_no_skilllist_or_sysmsg".to_string());
    }
    if skill_10_granted {
        gaps.push("request_acquire_skill_0x6c_granted_skill_10_without_spellbook_3039".to_string());
    }

    // Live positive + negative controls on isolated Human Mystic (class 10, Lv 7):
    // missing-book reject, private-store-sell busy guard reject, purchase book 1152 from Enverun (7892),
    // acquire Heal (1011) lv 1 via 0x6c, cast Heal (1011) live (0x48 + MP drop), duplicate lv 1 reject.
    const SB_ACC: &str = "headless_sb1";
    const SB_CHAR: &str = "HeadlessBookOne";
    const ENVERUN_ID: i32 = 7892;
    const ENVERUN_SPOT: (i32, i32, i32) = (107_082, 216_673, -3_592);
    const HEAL_SKILL_ID: i32 = 1011;
    const HEAL_BOOK_ID: i32 = 1152;
    match login_or_create_char(game_port, SB_ACC, SB_CHAR, 10, timeout) {
        Ok((mut sb, ui0)) => {
            let sb_actor_id = ui0.actor_id;
            let pos_res = (|| -> Result<(), String> {
                sb.bypass("admin-set-level 7 nolearn")?;
                sb.pump(Duration::from_millis(200));
                sb.bypass(&format!("admin-give-sp {SB_CHAR} 500"))?;
                sb.pump(Duration::from_millis(200));
                // Neg 1: eligible Mystic BEFORE buying Spellbook: Heal (1152) must reject with SP unchanged.
                let seq_nobook = sb.next_seq();
                sb.acquire_skill(HEAL_SKILL_ID, 1, 0)?;
                sb.pump(Duration::from_millis(250));
                let learned_without_book = sb
                    .packets_from(seq_nobook)
                    .filter(|p| p.opcode == Some(0x58))
                    .filter_map(|p| decode_skills_list(&p.body).ok())
                    .any(|sl| sl.skills.iter().any(|s| s.id == HEAL_SKILL_ID));
                if learned_without_book {
                    return Err(format!("acquire_skill_0x6c_granted_{HEAL_SKILL_ID}_before_buying_book_{HEAL_BOOK_ID}"));
                }
                if read_char_ro(db_path, SB_CHAR)?.sp != 500 {
                    return Err("sp_changed_on_rejected_missing_book_acquire_skill".to_string());
                }
                admin_give_adena(&mut sb, SB_CHAR, 5_000, timeout)?;
                let (_, _html) = talk_to_npc_at(&mut sb, ENVERUN_ID, ENVERUN_SPOT, timeout)?;
                let seq_list = sb.next_seq();
                sb.bypass("buy-shop npc")?;
                let list_pkt = sb
                    .wait_packet(seq_list, timeout, |p| p.opcode == Some(0x11))
                    .map_err(|e| format!("wait PurchaseList from Enverun ({ENVERUN_ID}): {e}"))?;
                let plist = decode_purchase_list(&list_pkt.body)
                    .map_err(|e| format!("decode PurchaseList: {e}"))?;
                if !plist.entries.iter().any(|&(id, _)| id == HEAL_BOOK_ID) {
                    return Err(format!("Enverun ({ENVERUN_ID}) shop missing Spellbook {HEAL_BOOK_ID}"));
                }
                let seq_buy = sb.next_seq();
                send_purchase_raw(&mut sb, plist.list_id, HEAL_BOOK_ID, 1)?;
                let inv_pkt = sb
                    .wait_packet(seq_buy, timeout, |p| p.opcode == Some(0x1b))
                    .map_err(|e| format!("wait ItemsList after buying book {HEAL_BOOK_ID}: {e}"))?;
                let inv = decode_items_list(&inv_pkt.body)
                    .map_err(|e| format!("decode ItemsList: {e}"))?;
                let book_oid = inv
                    .items
                    .iter()
                    .find(|it| it.item_id == HEAL_BOOK_ID)
                    .ok_or_else(|| format!("book {HEAL_BOOK_ID} missing from ItemsList after buy"))?
                    .object_id;
                let book_pre = read_item_amount_ro(db_path, SB_CHAR, HEAL_BOOK_ID)?;
                let sp_pre = read_char_ro(db_path, SB_CHAR)?.sp;
                if book_pre < 1 {
                    return Err(format!("book {HEAL_BOOK_ID} not in inventory after buy"));
                }

                // Neg 2 (busy guard): open Private Store Sell listing the spellbook -> 0x6c MUST reject.
                let seq_mgr = sb.next_seq();
                sb.send_raw(&[0x73])?;
                sb.wait_packet(seq_mgr, timeout, |p| p.opcode == Some(0x9a))
                    .map_err(|e| format!("wait PrivateStoreManageListSell (0x9a): {e}"))?;
                let seq_mt = sb.next_seq();
                sb.set_private_store_msg_sell("BookLock")?;
                sb.wait_packet(seq_mt, timeout, |p| p.opcode == Some(0x9c))
                    .map_err(|e| format!("wait PrivateStoreMsg (0x9c): {e}"))?;
                let seq_pl = sb.next_seq();
                sb.set_private_store_list_sell(false, &[(book_oid, 1, 1000)])?;
                sb.wait_packet(seq_pl, timeout, |p| p.opcode == Some(0x9c))
                    .map_err(|e| format!("wait PrivateStoreMsg after list (0x9c): {e}"))?;
                let seq_busy = sb.next_seq();
                sb.acquire_skill(HEAL_SKILL_ID, 1, 0)?;
                sb.pump(Duration::from_millis(250));
                let learned_while_selling = sb
                    .packets_from(seq_busy)
                    .filter(|p| p.opcode == Some(0x58))
                    .filter_map(|p| decode_skills_list(&p.body).ok())
                    .any(|sl| sl.skills.iter().any(|s| s.id == HEAL_SKILL_ID));
                sb.send_raw(&[0x76])?; // Quit Private Store Sell
                sb.pump(Duration::from_millis(200));
                if learned_while_selling
                    || read_item_amount_ro(db_path, SB_CHAR, HEAL_BOOK_ID)? != book_pre
                    || read_char_ro(db_path, SB_CHAR)?.sp != sp_pre
                {
                    return Err("acquire_skill_0x6c_mutated_state_during_private_store_sell".to_string());
                }

                // Pos 1: acquire Heal (1011) lv 1 cleanly.
                let seq_learn = sb.next_seq();
                sb.acquire_skill(HEAL_SKILL_ID, 1, 0)?;
                sb.pump(Duration::from_millis(300));
                let learned_heal = sb
                    .packets_from(seq_learn)
                    .filter(|p| p.opcode == Some(0x58))
                    .filter_map(|p| decode_skills_list(&p.body).ok())
                    .any(|sl| sl.skills.iter().any(|s| s.id == HEAL_SKILL_ID));
                if !learned_heal {
                    return Err(format!("acquire_skill_0x6c_did_not_grant_skill_{HEAL_SKILL_ID}_with_book_{HEAL_BOOK_ID}"));
                }
                let book_post = read_item_amount_ro(db_path, SB_CHAR, HEAL_BOOK_ID)?;
                let sp_post = read_char_ro(db_path, SB_CHAR)?.sp;
                if book_post != book_pre - 1 {
                    return Err(format!("book_{HEAL_BOOK_ID}_not_consumed({book_pre}->{book_post})"));
                }
                if sp_post != sp_pre - 160 {
                    return Err(format!("unexpected_sp_debit_on_heal_lv1({sp_pre}->{sp_post}, expected -160)"));
                }

                // Pos 2: actually cast the newly learned Heal (1011) live and verify MagicSkillUse (0x48) + MP deduction.
                let (ax, ay, az) = sb.actor_loc();
                select_target(&mut sb, sb_actor_id, ax, ay, az, timeout)?;
                let mp_before = latest_hp_mp_for(&sb, sb_actor_id, 0)
                    .1
                    .ok_or_else(|| "heal_1011_cast_missing_mp_before_status_update".to_string())?;
                let seq_cast = sb.next_seq();
                sb.skill_use(HEAL_SKILL_ID, false, false)?;
                let msu_pkt = sb
                    .wait_packet(seq_cast, timeout, |p| {
                        p.opcode == Some(0x48)
                            && decode_magic_skill_use(&p.body)
                                .is_ok_and(|m| m.actor_id == sb_actor_id && m.skill_id == HEAL_SKILL_ID && m.skill_level == 1)
                    })
                    .map_err(|e| format!("wait MagicSkillUse (0x48) for acquired Heal (1011) lv 1: {e}"))?;
                let _ = decode_magic_skill_use(&msu_pkt.body)
                    .map_err(|e| format!("decode Heal 0x48: {e}"))?;
                let su_pkt = sb
                    .wait_packet(msu_pkt.seq.saturating_add(1), timeout, |p| {
                        p.opcode == Some(0x0e)
                            && decode_status_update(&p.body).is_ok_and(|su| {
                                su.object_id == sb_actor_id
                                    && su.attrs.iter().any(|(a, _)| *a == ATTR_CUR_MP)
                            })
                    })
                    .map_err(|e| format!("wait StatusUpdate (0x0e) MP deduction for Heal (1011): {e}"))?;
                let mp_after = decode_status_update(&su_pkt.body)
                    .map_err(|e| format!("decode Heal StatusUpdate (0x0e): {e}"))?
                    .attrs
                    .iter()
                    .find(|(a, _)| *a == ATTR_CUR_MP)
                    .map(|&(_, v)| v)
                    .ok_or_else(|| "heal_1011_cast_missing_mp_after_status_update".to_string())?;
                if mp_after >= mp_before {
                    return Err(format!("heal_1011_cast_did_not_consume_mp({mp_before}->{mp_after})"));
                }

                // Neg 3: re-acquiring Heal level 1 must be rejected without deducting SP.
                sb.acquire_skill(HEAL_SKILL_ID, 1, 0)?;
                sb.pump(Duration::from_millis(200));
                let sp_dup = read_char_ro(db_path, SB_CHAR)?.sp;
                if sp_dup != sp_post {
                    return Err(format!("sp_deducted_on_duplicate_acquire_skill({sp_post}->{sp_dup})"));
                }
                Ok(())
            })();
            sb.logout_graceful(Duration::from_secs(2));
            if let Err(err) = pos_res {
                gaps.push(err);
            }
        }
        Err(err) => gaps.push(format!("skill_book_positive_control_login_failed:{err}")),
    }

    // Live class-lineage proof: Human Mystic (10) transfers to Cleric (15) without learning Ice Bolt (1184),
    // which lives ONLY on ancestor class 10 in tree.json (absent on Cleric 15 & Bishop 16).
    const SB2_ACC: &str = "headless_sb2";
    const SB2_CHAR: &str = "HeadlessBookTwo";
    const ICE_BOLT_SKILL_ID: i32 = 1184;
    const ICE_BOLT_BOOK_ID: i32 = 1049;
    match login_or_create_char(game_port, SB2_ACC, SB2_CHAR, 10, timeout) {
        Ok((mut sb2, _)) => {
            let lin_res = (|| -> Result<(), String> {
                sb2.bypass("admin-set-level 20 nolearn")?;
                sb2.pump(Duration::from_millis(200));
                let _ = talk_to_npc_at(&mut sb2, 7070, (15_795, 142_347, -2_680), timeout)?;
                sb2.bypass("change-class 15")?;
                sb2.pump(Duration::from_millis(250));
                if read_char_class_id_ro(db_path, SB2_CHAR)? != 15 {
                    return Err("failed_to_transfer_sb2_to_cleric_15".to_string());
                }
                sb2.bypass(&format!("admin-give-sp {SB2_CHAR} 1000"))?;
                admin_give_adena(&mut sb2, SB2_CHAR, 5_000, timeout)?;
                let (_, _) = talk_to_npc_at(&mut sb2, ENVERUN_ID, ENVERUN_SPOT, timeout)?;
                let seq_list = sb2.next_seq();
                sb2.bypass("buy-shop npc")?;
                let list_pkt = sb2
                    .wait_packet(seq_list, timeout, |p| p.opcode == Some(0x11))
                    .map_err(|e| format!("sb2 wait PurchaseList from Enverun: {e}"))?;
                let plist = decode_purchase_list(&list_pkt.body)
                    .map_err(|e| format!("sb2 decode PurchaseList: {e}"))?;
                let seq_buy = sb2.next_seq();
                send_purchase_raw(&mut sb2, plist.list_id, ICE_BOLT_BOOK_ID, 1)?;
                sb2.wait_packet(seq_buy, timeout, |p| p.opcode == Some(0x1b))
                    .map_err(|e| format!("sb2 wait ItemsList after buying book {ICE_BOLT_BOOK_ID}: {e}"))?;
                let sp0 = read_char_ro(db_path, SB2_CHAR)?.sp;
                let bk0 = read_item_amount_ro(db_path, SB2_CHAR, ICE_BOLT_BOOK_ID)?;
                let seq_l1 = sb2.next_seq();
                sb2.acquire_skill(ICE_BOLT_SKILL_ID, 1, 0)?;
                sb2.pump(Duration::from_millis(250));
                let learned_l1 = sb2
                    .packets_from(seq_l1)
                    .filter(|p| p.opcode == Some(0x58))
                    .filter_map(|p| decode_skills_list(&p.body).ok())
                    .any(|sl| sl.skills.iter().any(|s| s.id == ICE_BOLT_SKILL_ID && s.level == 1));
                if !learned_l1 {
                    return Err("cleric_15_failed_to_inherit_ancestor_ice_bolt_1184_lv1".to_string());
                }
                let sp1 = read_char_ro(db_path, SB2_CHAR)?.sp;
                let bk1 = read_item_amount_ro(db_path, SB2_CHAR, ICE_BOLT_BOOK_ID)?;
                if bk1 != bk0 - 1 || sp1 != sp0 - 240 {
                    return Err(format!("cleric_15_ice_bolt_lv1_debit_mismatch(bk:{bk0}->{bk1},sp:{sp0}->{sp1})"));
                }
                // Rank 2 from ancestor class 10 must succeed without a second spellbook.
                let seq_l2 = sb2.next_seq();
                sb2.acquire_skill(ICE_BOLT_SKILL_ID, 2, 0)?;
                sb2.pump(Duration::from_millis(250));
                let learned_l2 = sb2
                    .packets_from(seq_l2)
                    .filter(|p| p.opcode == Some(0x58))
                    .filter_map(|p| decode_skills_list(&p.body).ok())
                    .any(|sl| sl.skills.iter().any(|s| s.id == ICE_BOLT_SKILL_ID && s.level == 2));
                let sp2 = read_char_ro(db_path, SB2_CHAR)?.sp;
                if !learned_l2 || sp2 >= sp1 {
                    return Err(format!("cleric_15_failed_to_inherit_ancestor_ice_bolt_1184_lv2(ok={learned_l2},sp:{sp1}->{sp2})"));
                }
                Ok(())
            })();
            sb2.logout_graceful(Duration::from_secs(2));
            if let Err(err) = lin_res {
                gaps.push(err);
            }
        }
        Err(err) => gaps.push(format!("skill_lineage_control_login_failed:{err}")),
    }

    // Strict schema + substance validation of the entire C4 skill catalog (no dummy/deleted stubs)
    // and strict malformed-row-free referential integrity of c4-skill-books.json.
    let (catalog, schema_errors) = load_and_validate_skill_catalog(data_dir).map_err(fail_msg)?;
    if !schema_errors.is_empty() {
        let preview: Vec<&str> = schema_errors.iter().take(12).map(String::as_str).collect();
        gaps.push(format!("skill_catalog_schema_errors({}):{}", schema_errors.len(), preview.join(",")));
    }
    let item_ids = load_all_item_ids(data_dir).map_err(fail_msg)?;
    let mut seen_book_skills = BTreeSet::new();
    let mut malformed_books = Vec::new();
    let mut duplicate_book_skills = Vec::new();
    let mut missing_book_skills = Vec::new();
    let mut missing_book_items = Vec::new();
    for (idx, entry) in book_pairs.iter().enumerate() {
        let Some(pair) = entry.as_array().filter(|a| a.len() == 2) else {
            malformed_books.push(format!("idx_{idx}"));
            continue;
        };
        let sid = pair[0].as_i64().and_then(|v| i32::try_from(v).ok()).filter(|&v| v > 0);
        let bid = pair[1].as_i64().and_then(|v| i32::try_from(v).ok()).filter(|&v| v > 0);
        let (Some(sid), Some(bid)) = (sid, bid) else {
            malformed_books.push(format!("idx_{idx}:{entry}"));
            continue;
        };
        if !seen_book_skills.insert(sid) {
            duplicate_book_skills.push(sid);
        }
        if !catalog.contains_key(&sid) {
            missing_book_skills.push(sid);
        }
        if !item_ids.contains(&bid) {
            missing_book_items.push((sid, bid));
        }
    }
    if !malformed_books.is_empty() {
        gaps.push(format!("c4_skill_books_malformed:{malformed_books:?}"));
    }
    if !duplicate_book_skills.is_empty() {
        gaps.push(format!("c4_skill_books_duplicates:{duplicate_book_skills:?}"));
    }
    if !missing_book_skills.is_empty() {
        gaps.push(format!("c4_skill_books_missing_skills:{missing_book_skills:?}"));
    }
    if !missing_book_items.is_empty() {
        gaps.push(format!("c4_skill_books_missing_items:{missing_book_items:?}"));
    }
    if catalog.len() < 1800 {
        gaps.push(format!("skill_catalog_incomplete: valid_unique_ids={} < 1800", catalog.len()));
    }
    for &req_id in &[
        1323, 1243, 1016, 1056, 1350, 1351, 316, 317, 318, 325, 326, 327, 330, 332, 333, 334,
        1262, 1312, 1313, 1314, 1315, 1324, 1325, 1326, 1327, 1368, 1369, 1370, 1371, 1372, 1373,
    ] {
        if !catalog.contains_key(&req_id) {
            gaps.push(format!("skill_{req_id}_missing_from_data_catalog"));
        }
    }
    // Iconic skill substance guards (catches dummy stub records even if ID exists).
    match catalog.get(&1323) {
        Some(s) if s.name == "Blessing of Noblesse" && s.buff_ms == 3_600_000 && s.first_item_id == 3031 && s.level_count >= 1 => {}
        _ => gaps.push("skill_1323_blessing_of_noblesse_metadata_mismatch".to_string()),
    }
    match catalog.get(&1011) {
        Some(s) if s.name == "Heal" && s.level_count >= 18 => {}
        _ => gaps.push("skill_1011_heal_metadata_mismatch".to_string()),
    }
    match catalog.get(&1262) {
        Some(s) if s.name == "Transfer Pain" && s.level_count >= 5 => {}
        _ => gaps.push("skill_1262_transfer_pain_metadata_mismatch".to_string()),
    }
    match catalog.get(&1283) {
        Some(s) if s.name == "Soul Guard" && s.level_count >= 13 => {}
        _ => gaps.push("skill_1283_soul_guard_metadata_mismatch".to_string()),
    }
    if !gaps.is_empty() {
        return Err(fail_ev(
            "skill book acquisition (0x6c) or mandatory C4 skill catalog incomplete",
            gaps.join("; "),
        ));
    }
    Ok(format!("skill book catalog ({book_count} entries, strict referential integrity), live 0x6c neg+busy+pos+cast+lineage controls, and {} schema-validated C4 skills verified", catalog.len()))
}

fn check_4_16_clan_hall_doors_and_catalog(
    c1: &mut C4WireClient,
    data_dir: &Path,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    // Live TCP: teleport right next to Giran Clan Hall door 22220012 and assert DoorInfo (0x4c) arrives.
    let seq_tp = admin_teleport_and_appear(
        c1,
        GIRAN_CH_DOOR_SPOT.0,
        GIRAN_CH_DOOR_SPOT.1,
        GIRAN_CH_DOOR_SPOT.2,
        timeout,
    )
    .map_err(fail_msg)?;
    let saw_ch_door_info = c1
        .packets_from(seq_tp)
        .filter(|p| p.opcode == Some(0x4c))
        .filter_map(|p| decode_door_info(&p.body).ok())
        .any(|d| d.door_id == GIRAN_CH_DOOR_ID);
    if !saw_ch_door_info {
        gaps.push(format!(
            "live_clan_hall_door_{GIRAN_CH_DOOR_ID}_missing_DoorInfo_0x4c"
        ));
    }
    // Negative control: non-owner toggling CH door must not emit DoorStatusUpdate (0x4d) open=1.
    let seq_tog = c1.next_seq();
    c1.bypass(&format!("clan-hall door {GIRAN_CH_HALL_ID}")).map_err(fail_msg)?;
    c1.pump(Duration::from_millis(300));
    let opened_for_non_owner = c1
        .packets_from(seq_tog)
        .filter(|p| p.opcode == Some(0x4d))
        .filter_map(|p| decode_door_status_update(&p.body).ok())
        .any(|d| d.is_open);
    if opened_for_non_owner {
        gaps.push("non_owner_clan_hall_door_toggle_emitted_0x4d_open".to_string());
    }

    let ch_doors_path = data_dir.join("ClanHalls/doors.json");
    let raw = fs::read_to_string(&ch_doors_path).map_err(|e| fail_msg(format!("read CH doors: {e}")))?;
    let doors: Value = serde_json::from_str(&raw).map_err(|e| fail_msg(format!("parse CH doors: {e}")))?;
    let ch_door_count = doors.as_array().map_or(0, Vec::len);
    if ch_door_count < 40 {
        gaps.push(format!("clan_hall_doors_count_low: {ch_door_count}"));
    }
    let goe_path = data_dir.join("World/garden_of_eva_doors.json");
    if !goe_path.is_file() {
        gaps.push("garden_of_eva_doors_json_missing".to_string());
    }
    let mut non_castle_files = Vec::new();
    if let Ok(entries) = fs::read_dir(data_dir.join("World")) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.to_ascii_lowercase().contains("door") {
                non_castle_files.push(name);
            }
        }
    }
    non_castle_files.sort();
    for needed in ["cruma", "sepulcher", "colosseum", "valakas"] {
        if !non_castle_files
            .iter()
            .any(|n| n.to_ascii_lowercase().contains(needed))
        {
            gaps.push(format!("non_castle_door_catalog_missing_{needed}"));
        }
    }
    if !gaps.is_empty() {
        return Err(fail_ev(
            format!("clan hall door wire packets (0x4c/0x4d) or door catalog incomplete (ch_doors={ch_door_count}, world_door_files={non_castle_files:?})"),
            gaps.join("; "),
        ));
    }
    Ok(format!("clan hall door 0x4c/0x4d live check and {ch_door_count} door catalogs verified"))
}

fn check_4_17_environmental_zones_and_arenas(
    game_port: u16,
    c1: &mut C4WireClient,
    c2: &mut C4WireClient,
    db_path: &Path,
    data_dir: &Path,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let mut gaps = Vec::new();
    // Positive control: Giran Arena bounds helper.
    if !is_in_giran_arena(73_000.0, 142_760.0, -3_768.0)
        || is_in_giran_arena(73_890.0, 142_656.0, -3_778.0)
    {
        gaps.push("giran_arena_bounds_positive_or_negative_mismatch".to_string());
    }

    // Check environmental zone catalog files under data/World/ (damage/poison/swamp/mother_tree).
    let mut world_files = Vec::new();
    if let Ok(entries) = fs::read_dir(data_dir.join("World")) {
        for e in entries.flatten() {
            world_files.push(e.file_name().to_string_lossy().to_ascii_lowercase());
        }
    }
    for zone_kind in ["damage", "poison", "swamp", "mother_tree"] {
        if !world_files.iter().any(|f| f.contains(zone_kind)) {
            gaps.push(format!("env_zone_catalog_missing_{zone_kind}"));
        }
    }

    // Live TCP arena check across Giran Arena, Gludin Arena, Monster Derby, and Colosseum 1.
    // Ensure c1 is high level, c2 is low level, and check karma/pk delta on kill inside each arena.
    admin_set_level(c1, 40, timeout).map_err(fail_msg)?;
    admin_set_level(c2, 1, timeout).map_err(fail_msg)?;
    let (mut prev_karma, mut prev_pk) = read_char_ro(db_path, CHAR_1)
        .map(|r| (i32::try_from(r.karma).unwrap_or(0), r.pk))
        .unwrap_or((0, 0));

    for &(arena_name, inside_spot, _outside_spot) in ARENA_SPOTS {
        match kill_char_for_pk(c1, CHAR_1, c2, CHAR_2, db_path, inside_spot, timeout) {
            Ok((karma_after, pk_after)) => {
                if karma_after != prev_karma || pk_after != prev_pk {
                    gaps.push(format!(
                        "{arena_name}_awarded_karma_pk_inside_arena(karma:{prev_karma}->{karma_after},pk:{prev_pk}->{pk_after})"
                    ));
                }
                prev_karma = karma_after;
                prev_pk = pk_after;
            }
            Err(e) => gaps.push(format!("{arena_name}_kill_probe_failed:{e}")),
        }
    }

    // Outside-arena negative control: killing c2 outside Giran Arena MUST award karma & PK.
    let giran_outside = ARENA_SPOTS[0].2;
    if is_in_giran_arena(
        f64::from(giran_outside.0),
        f64::from(giran_outside.1),
        f64::from(giran_outside.2),
    ) {
        gaps.push("giran_outside_spot_unexpectedly_inside_arena".to_string());
    } else {
        match login_or_create_char(game_port, ACCOUNT_4, CHAR_4, 0, timeout) {
            Ok((mut c_out, _)) => {
                let setup_res = admin_set_level(&mut c_out, 40, timeout)
                    .and_then(|_| admin_give_adena(&mut c_out, CHAR_4, 50_000, timeout))
                    .and_then(|_| admin_shop_buy(&mut c_out, "weapon-none", 1, 1, timeout))
                    .and_then(|items| {
                        let wpn = items
                            .iter()
                            .find(|i| i.item_id == 1)
                            .ok_or_else(|| "weapon 1 missing after admin_shop_buy".to_string())?;
                        c_out.use_item(wpn.object_id)?;
                        c_out.pump(Duration::from_millis(120));
                        Ok(())
                    });
                if let Err(e) = setup_res {
                    gaps.push(format!("giran_outside_arena_setup_failed:{e}"));
                } else {
                    match kill_char_for_pk(&mut c_out, CHAR_4, c2, CHAR_2, db_path, giran_outside, timeout) {
                        Ok((out_karma, out_pk)) => {
                            if out_karma <= 0 || out_pk <= 0 {
                                gaps.push(format!(
                                    "giran_outside_arena_did_not_award_karma_pk(karma={out_karma},pk={out_pk})"
                                ));
                            }
                        }
                        Err(e) => gaps.push(format!("giran_outside_arena_kill_probe_failed:{e}")),
                    }
                }
                c_out.logout_graceful(Duration::from_secs(2));
            }
            Err(e) => gaps.push(format!("giran_outside_arena_killer_login_failed:{e}")),
        }
    }

    // Live TCP swamp zone speed reduction check (outside vs inside Cruma Marshlands).
    if let Some(aid) = c1.actor_id() {
        let seq_town = admin_teleport_and_appear(c1, 83_400, 147_943, -3_404, timeout).map_err(fail_msg)?;
        let spd_outside = latest_user_info_for(c1, aid, seq_town).map(|ui| ui.run_spd);
        let seq_swamp = admin_teleport_and_appear(c1, SWAMP_SPOT.0, SWAMP_SPOT.1, SWAMP_SPOT.2, timeout).map_err(fail_msg)?;
        c1.pump(Duration::from_millis(600));
        let spd_swamp = latest_user_info_for(c1, aid, seq_swamp).map(|ui| ui.run_spd);
        if let (Some(out_s), Some(in_s)) = (spd_outside, spd_swamp)
            && in_s >= out_s
        {
            gaps.push(format!("swamp_zone_did_not_slow_run_spd({out_s}->{in_s})"));
        } else if spd_outside.is_none() || spd_swamp.is_none() {
            gaps.push(format!("swamp_zone_missing_user_info(out={spd_outside:?},in={spd_swamp:?})"));
        }

        // Live TCP damage/lava zone probe: capture fresh pre-entry HP and require strict HP drop within 2.5s.
        let hp_enter = latest_hp_mp_for(c1, aid, seq_swamp)
            .0
            .or_else(|| latest_user_info_for(c1, aid, seq_swamp).and_then(|ui| u32::try_from(ui.hp).ok()));
        let seq_dmg = admin_teleport_and_appear(c1, DAMAGE_ZONE_SPOT.0, DAMAGE_ZONE_SPOT.1, DAMAGE_ZONE_SPOT.2, timeout)
            .map_err(fail_msg)?;
        c1.pump(Duration::from_millis(2500));
        let hp_after = latest_hp_mp_for(c1, aid, seq_dmg)
            .0
            .or_else(|| latest_user_info_for(c1, aid, seq_dmg).and_then(|ui| u32::try_from(ui.hp).ok()));
        let pre_mt_effects: std::collections::BTreeSet<i32> = c1
            .packets_from(0)
            .filter(|p| p.opcode == Some(0x7f))
            .filter_map(|p| decode_abnormal_status_entries(&p.body).ok())
            .flat_map(|v| v.into_iter().map(|(sid, _, _)| sid))
            .collect();
        if hp_after.zip(hp_enter).is_none_or(|(a, b)| a >= b) {
            gaps.push(format!("damage_zone_no_hp_loss(hp={hp_enter:?}->{hp_after:?})"));
        }

        // Live TCP Mother Tree negative control: Human (race=0) MUST NOT receive Elf-only
        // Mother Tree regen effect (0x7f) or SystemMessage (114).
        let seq_mt_human = admin_teleport_and_appear(c1, MOTHER_TREE_SPOT.0, MOTHER_TREE_SPOT.1, MOTHER_TREE_SPOT.2, timeout)
            .map_err(fail_msg)?;
        c1.pump(Duration::from_millis(1500));
        let human_new_mt_effect = c1
            .packets_from(seq_mt_human)
            .filter(|p| p.opcode == Some(0x7f))
            .filter_map(|p| decode_abnormal_status_entries(&p.body).ok())
            .any(|v| v.iter().any(|(sid, _, _)| !pre_mt_effects.contains(sid)));
        let human_mt_sysmsg = c1.packets_from(seq_mt_human).any(|p| {
            p.opcode == Some(0x64)
                && decode_system_message(&p.body).is_ok_and(|m| m.message_id == 114)
        });
        if human_new_mt_effect || human_mt_sysmsg {
            gaps.push(format!(
                "mother_tree_wrongly_applied_to_human(new_0x7f={human_new_mt_effect},sysmsg_114={human_mt_sysmsg})"
            ));
        }

        // Live TCP Mother Tree positive control: Elven Fighter (race=1, class_id=18) MUST receive
        // a NEW 0x7f effect ID OR C4 Mother Tree shadow enter SystemMessage (114).
        match login_or_create_char(game_port, ACCOUNT_3, CHAR_3, ELVEN_FIGHTER_CLASS_ID, timeout) {
            Ok((mut c_elf, _)) => {
                let elf_pre_effects: std::collections::BTreeSet<i32> = c_elf
                    .packets_from(0)
                    .filter(|p| p.opcode == Some(0x7f))
                    .filter_map(|p| decode_abnormal_status_entries(&p.body).ok())
                    .flat_map(|v| v.into_iter().map(|(sid, _, _)| sid))
                    .collect();
                match admin_teleport_and_appear(
                    &mut c_elf,
                    MOTHER_TREE_SPOT.0,
                    MOTHER_TREE_SPOT.1,
                    MOTHER_TREE_SPOT.2,
                    timeout,
                ) {
                    Ok(seq_mt_elf) => {
                        c_elf.pump(Duration::from_millis(1500));
                        let saw_new_mt_effect = c_elf
                            .packets_from(seq_mt_elf)
                            .filter(|p| p.opcode == Some(0x7f))
                            .filter_map(|p| decode_abnormal_status_entries(&p.body).ok())
                            .any(|v| v.iter().any(|(sid, _, _)| !elf_pre_effects.contains(sid)));
                        let saw_mt_sysmsg = c_elf.packets_from(seq_mt_elf).any(|p| {
                            p.opcode == Some(0x64)
                                && decode_system_message(&p.body).is_ok_and(|m| m.message_id == 114)
                        });
                        if !saw_new_mt_effect && !saw_mt_sysmsg {
                            gaps.push(format!(
                                "mother_tree_no_regen_effect_on_elf(new_0x7f={saw_new_mt_effect},sysmsg_114={saw_mt_sysmsg})"
                            ));
                        }
                    }
                    Err(e) => gaps.push(format!("mother_tree_elf_teleport_failed:{e}")),
                }
                c_elf.logout_graceful(Duration::from_secs(2));
            }
            Err(e) => gaps.push(format!("mother_tree_elf_login_failed:{e}")),
        }
    } else {
        gaps.push("missing_actor_id_for_env_zone_probes".to_string());
    }

    if !gaps.is_empty() {
        return Err(fail_ev(
            "environmental zones or combat arena protection incomplete",
            gaps.join("; "),
        ));
    }
    Ok("all 4 arenas protected and environmental zone catalogs present".to_string())
}

pub fn run(config: &OracleConfig) -> OracleModuleResult {
    let start = Instant::now();
    let mut ctx = OracleCtx::new(GROUP);
    ctx.set_progress(config.progress);
    let timeout = config.timeout.max(Duration::from_secs(6));

    let all_ids = [
        "c4_services_world::multisell_list_tax_enchant",
        "c4_services_world::quest_limit_16",
        "c4_services_world::quest_registry_completeness",
        "c4_services_world::quest_playthroughs_e2e",
        "c4_services_world::consumable_skill_integrity",
        "c4_services_world::skill_books_and_catalog",
        "c4_services_world::clan_hall_doors_and_catalog",
        "c4_services_world::environmental_zones_and_arenas",
        "c4_services_world::karma_npc_refusal",
        "c4_services_world::chat_channels_all",
        "c4_services_world::friend_list",
        "c4_services_world::block_list",
        "c4_services_world::evaluate_recommend",
        "c4_services_world::social_emotes",
        "c4_services_world::walk_run_toggle",
    ];
    if !all_ids.iter().any(|id| config.matches_check(id)) {
        let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        return ctx.into_result(&[GROUP], elapsed);
    }

    let _slot = config.acquire_server_slot();
    let (harness, game_port) = match spawn_parity_harness(config, "l2-oracle-c4-services-", false) {
        Ok(pair) => pair,
        Err(err) => {
            record_check(&mut ctx, "c4_services_world::harness_ready", GROUP, Err(fail_msg(err)));
            let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            return ctx.into_result(&[GROUP], elapsed);
        }
    };

    let need_shared_pair = [
        "c4_services_world::multisell_list_tax_enchant",
        "c4_services_world::quest_limit_16",
        "c4_services_world::quest_registry_completeness",
        "c4_services_world::consumable_skill_integrity",
        "c4_services_world::skill_books_and_catalog",
        "c4_services_world::clan_hall_doors_and_catalog",
        "c4_services_world::environmental_zones_and_arenas",
        "c4_services_world::karma_npc_refusal",
    ]
    .iter()
    .any(|id| config.matches_check(id));

    let db_path = harness.db_path().to_path_buf();
    if need_shared_pair {
        let mut c1 = match login_or_create_char(game_port, ACCOUNT_1, CHAR_1, 0, timeout) {
            Ok((c, _)) => c,
            Err(err) => {
                record_check(&mut ctx, "c4_services_world::login_char1", GROUP, Err(fail_msg(err)));
                finalize_harness(&mut ctx, harness);
                let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
                return ctx.into_result(&[GROUP], elapsed);
            }
        };
        let mut c2 = match login_or_create_char(game_port, ACCOUNT_2, CHAR_2, 0, timeout) {
            Ok((c, _)) => c,
            Err(err) => {
                record_check(&mut ctx, "c4_services_world::login_char2", GROUP, Err(fail_msg(err)));
                c1.close_now();
                finalize_harness(&mut ctx, harness);
                let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
                return ctx.into_result(&[GROUP], elapsed);
            }
        };

        // Give starter adena and equip a weapon for PK/arena checks.
        let _ = admin_give_adena(&mut c1, CHAR_1, 500_000, timeout); // best-effort setup; individual checks fail cleanly if lacking
        if let Ok(items) = admin_shop_buy(&mut c1, "weapon-none", 1, 1, timeout)
            && let Some(wpn) = items.iter().find(|i| i.item_id == 1)
        {
            let _ = c1.use_item(wpn.object_id); // best-effort equip starter weapon
            c1.pump(Duration::from_millis(120));
        }

        // Run non-PK checks first while c1 has karma == 0.
        if config.matches_check("c4_services_world::multisell_list_tax_enchant") {
            let r_4_2 = check_4_2_multisell_list_tax_enchant(&mut c1, &db_path, timeout);
            record_check(&mut ctx, "c4_services_world::multisell_list_tax_enchant", GROUP, r_4_2);
        }
        if config.matches_check("c4_services_world::quest_limit_16") {
            let r_4_3 = check_4_3_quest_limit_16(&mut c1, timeout);
            record_check(&mut ctx, "c4_services_world::quest_limit_16", GROUP, r_4_3);
        }
        if config.matches_check("c4_services_world::quest_registry_completeness") {
            let r_4_4 = check_4_4_quest_registry_completeness(game_port, &mut c1, &db_path, &config.data_dir, timeout);
            record_check(&mut ctx, "c4_services_world::quest_registry_completeness", GROUP, r_4_4);
        }
        if config.matches_check("c4_services_world::consumable_skill_integrity") {
            let r_4_12 = check_4_12_consumable_skill_integrity(game_port, &mut c1, &mut c2, &db_path, &config.data_dir, timeout);
            record_check(&mut ctx, "c4_services_world::consumable_skill_integrity", GROUP, r_4_12);
        }
        if config.matches_check("c4_services_world::skill_books_and_catalog") {
            let r_4_13 = check_4_13_skill_books_and_catalog(game_port, &mut c1, &db_path, &config.data_dir, timeout);
            record_check(&mut ctx, "c4_services_world::skill_books_and_catalog", GROUP, r_4_13);
        }
        if config.matches_check("c4_services_world::clan_hall_doors_and_catalog") {
            let r_4_16 = check_4_16_clan_hall_doors_and_catalog(&mut c1, &config.data_dir, timeout);
            record_check(&mut ctx, "c4_services_world::clan_hall_doors_and_catalog", GROUP, r_4_16);
        }
        // Arena check runs BEFORE karma PK check so c1 starts clean with karma == 0.
        if config.matches_check("c4_services_world::environmental_zones_and_arenas") {
            let r_4_17 = check_4_17_environmental_zones_and_arenas(game_port, &mut c1, &mut c2, &db_path, &config.data_dir, timeout);
            record_check(&mut ctx, "c4_services_world::environmental_zones_and_arenas", GROUP, r_4_17);
        }

        c1.logout_graceful(Duration::from_secs(3));
        c2.logout_graceful(Duration::from_secs(3));
    }

    // Isolated D6 quest playthrough E2E check uses a dedicated synthetic account so it never taints c1/c2.
    if config.matches_check("c4_services_world::quest_playthroughs_e2e") {
        let r_d6 = check_d6_quest_playthroughs_e2e(game_port, &db_path, timeout);
        record_check(&mut ctx, "c4_services_world::quest_playthroughs_e2e", GROUP, r_d6);
    }

    // Isolated D9 checks use dedicated synthetic accounts so they never taint c1/c2 or each other.
    if config.matches_check("c4_services_world::walk_run_toggle") {
        let r = check_d9_walk_run_toggle(game_port, timeout);
        record_check(&mut ctx, "c4_services_world::walk_run_toggle", GROUP, r);
    }
    if config.matches_check("c4_services_world::social_emotes") {
        let r = check_d9_social_emotes(game_port, timeout);
        record_check(&mut ctx, "c4_services_world::social_emotes", GROUP, r);
    }
    if config.matches_check("c4_services_world::block_list") {
        let r = check_d9_block_list(game_port, timeout);
        record_check(&mut ctx, "c4_services_world::block_list", GROUP, r);
    }
    if config.matches_check("c4_services_world::friend_list") {
        let r = check_d9_friend_list(game_port, timeout);
        record_check(&mut ctx, "c4_services_world::friend_list", GROUP, r);
    }
    if config.matches_check("c4_services_world::evaluate_recommend") {
        let r = check_d9_evaluate_recommend(game_port, timeout);
        record_check(&mut ctx, "c4_services_world::evaluate_recommend", GROUP, r);
    }
    if config.matches_check("c4_services_world::chat_channels_all") {
        let r = check_d9_chat_channels_all(game_port, timeout);
        record_check(&mut ctx, "c4_services_world::chat_channels_all", GROUP, r);
    }
    // Run karma refusal on a dedicated fresh karma==0 pair (c5/c6) so full-module
    // execution is isolated from c1's arena/PK state in check_4_17.
    if config.matches_check("c4_services_world::karma_npc_refusal") {
        let r_4_1 = match (
            login_or_create_char(game_port, ACCOUNT_5, CHAR_5, 0, timeout),
            login_or_create_char(game_port, ACCOUNT_6, CHAR_6, 0, timeout),
        ) {
            (Ok((mut c5, _)), Ok((mut c6, _))) => {
                let _ = admin_give_adena(&mut c5, CHAR_5, 500_000, timeout);
                let res = check_4_1_karma_npc_refusal(&mut c5, CHAR_5, &mut c6, CHAR_6, &db_path, timeout);
                c5.logout_graceful(Duration::from_secs(3));
                c6.logout_graceful(Duration::from_secs(3));
                res
            }
            (Err(e), _) => Err(fail_ev("karma_npc_refusal login CHAR_5 failed", e)),
            (Ok((mut c5, _)), Err(e)) => {
                c5.close_now();
                Err(fail_ev("karma_npc_refusal login CHAR_6 failed", e))
            }
        };
        record_check(&mut ctx, "c4_services_world::karma_npc_refusal", GROUP, r_4_1);
    }

    finalize_harness(&mut ctx, harness);
    let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    ctx.into_result(&[GROUP], elapsed)
}

fn check_d9_walk_run_toggle(
    game_port: u16,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let (mut a, ui0) = login_or_create_char(game_port, "headless_wr1", "HeadlessWrOne", 0, timeout)
        .map_err(fail_msg)?;
    let (mut b, _) = login_or_create_char(game_port, "headless_wr2", "HeadlessWrTwo", 0, timeout)
        .map_err(|e| {
            a.logout_graceful(Duration::from_secs(2));
            fail_msg(e)
        })?;
    let res = (|| -> Result<String, (String, Option<String>)> {
        let a_id = ui0.actor_id;
        admin_teleport_and_appear(&mut a, OPEN_FIELD_SPOT.0, OPEN_FIELD_SPOT.1, OPEN_FIELD_SPOT.2, timeout)
            .map_err(fail_msg)?;
        admin_teleport_and_appear(&mut b, OPEN_FIELD_SPOT.0 + 40, OPEN_FIELD_SPOT.1, OPEN_FIELD_SPOT.2, timeout)
            .map_err(fail_msg)?;
        b.pump(Duration::from_millis(200));

        if ui0.run_spd <= ui0.walk_spd || ui0.walk_spd <= 0 {
            return Err(fail_ev(
                "invalid base run/walk speed in UserInfo",
                format!("run_spd={}, walk_spd={}", ui0.run_spd, ui0.walk_spd),
            ));
        }

        // Toggle to walking.
        let sa = a.next_seq();
        let sb = b.next_seq();
        a.action_use(0x01, false, false).map_err(fail_msg)?;
        let wr_a = a
            .wait_packet(sa, timeout, |p| {
                p.opcode == Some(0x2e)
                    && decode_walk_and_run(&p.body).is_ok_and(|(oid, _)| oid == a_id)
            })
            .map_err(|e| fail_ev("self did not receive WalkAndRun(0x2e) on walk toggle", e))?;
        let (_, mode_a) = decode_walk_and_run(&wr_a.body).map_err(|e| fail_msg(format!("{e}")))?;
        let wr_b = b
            .wait_packet(sb, timeout, |p| {
                p.opcode == Some(0x2e)
                    && decode_walk_and_run(&p.body).is_ok_and(|(oid, _)| oid == a_id)
            })
            .map_err(|e| fail_ev("viewer did not receive WalkAndRun(0x2e) on walk toggle", e))?;
        let (_, mode_b) = decode_walk_and_run(&wr_b.body).map_err(|e| fail_msg(format!("{e}")))?;
        let ci_walk = b
            .wait_packet(sb, timeout, |p| {
                p.opcode == Some(0x03)
                    && decode_char_info(&p.body).is_ok_and(|ci| ci.actor_id == a_id)
            })
            .map_err(|e| fail_ev("viewer did not receive CharInfo on walk toggle", e))?;
        let ci_walk_dec = decode_char_info(&ci_walk.body).map_err(|e| fail_msg(format!("{e}")))?;
        if mode_a != 0 || mode_b != 0 || ci_walk_dec.running != 0 {
            return Err(fail_ev(
                "walk toggle wire state mismatch",
                format!("mode_a={mode_a}, mode_b={mode_b}, char_info.running={}", ci_walk_dec.running),
            ));
        }

        // Measure actual walk displacement over 1200ms using out-of-tolerance StopMove -> authoritative server pos.
        let (x0, y0, z0) = OPEN_FIELD_SPOT;
        let sm_seq = a.next_seq();
        a.move_to(x0 + 1500, y0, z0, x0, y0, z0).map_err(fail_msg)?;
        let _ = a
            .wait_packet(sm_seq, timeout, |p| {
                p.opcode == Some(0x01)
                    && p.body.len() >= 5
                    && i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]) == a_id
            })
            .map_err(|e| fail_ev("walk MoveToLocation(0x01) missing", e))?;
        let t_walk = Instant::now();
        std::thread::sleep(Duration::from_millis(1200));
        let stop_seq = a.next_seq();
        a.stop_move(x0 + 5000, y0, z0, 0).map_err(fail_msg)?;
        let stop_w = a
            .wait_packet(stop_seq, timeout, |p| {
                p.opcode == Some(0x47)
                    && decode_stop_move_loc(&p.body).is_ok_and(|(oid, ..)| oid == a_id)
            })
            .map_err(|e| fail_ev("walk StopMove(0x47) missing", e))?;
        let walk_ms = t_walk.elapsed().as_secs_f64() * 1000.0;
        let (_, wx1, wy1, wz1) = decode_stop_move_loc(&stop_w.body).map_err(|e| fail_msg(format!("{e}")))?;
        let walk_dist = (f64::from(wx1 - x0)).hypot(f64::from(wy1 - y0));
        let walk_rate = walk_dist / (walk_ms / 1000.0);

        // Toggle back to running.
        let sa = a.next_seq();
        let sb = b.next_seq();
        a.action_use(0x01, false, false).map_err(fail_msg)?;
        let rr_a = a
            .wait_packet(sa, timeout, |p| {
                p.opcode == Some(0x2e)
                    && decode_walk_and_run(&p.body).is_ok_and(|(oid, _)| oid == a_id)
            })
            .map_err(|e| fail_ev("self did not receive WalkAndRun(0x2e) on run toggle", e))?;
        let (_, rmode_a) = decode_walk_and_run(&rr_a.body).map_err(|e| fail_msg(format!("{e}")))?;
        let ci_run = b
            .wait_packet(sb, timeout, |p| {
                p.opcode == Some(0x03)
                    && decode_char_info(&p.body).is_ok_and(|ci| ci.actor_id == a_id)
            })
            .map_err(|e| fail_ev("viewer did not receive CharInfo on run toggle", e))?;
        let ci_run_dec = decode_char_info(&ci_run.body).map_err(|e| fail_msg(format!("{e}")))?;
        if rmode_a != 1 || ci_run_dec.running != 1 {
            return Err(fail_ev(
                "run toggle wire state mismatch",
                format!("mode_a={rmode_a}, char_info.running={}", ci_run_dec.running),
            ));
        }

        // Measure actual run displacement over the same 1200ms.
        let rm_seq = a.next_seq();
        a.move_to(wx1 + 1500, wy1, wz1, wx1, wy1, wz1).map_err(fail_msg)?;
        let _ = a
            .wait_packet(rm_seq, timeout, |p| {
                p.opcode == Some(0x01)
                    && p.body.len() >= 5
                    && i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]) == a_id
            })
            .map_err(|e| fail_ev("run MoveToLocation(0x01) missing", e))?;
        let t_run = Instant::now();
        std::thread::sleep(Duration::from_millis(1200));
        let rstop_seq = a.next_seq();
        a.stop_move(wx1 + 5000, wy1, wz1, 0).map_err(fail_msg)?;
        let stop_r = a
            .wait_packet(rstop_seq, timeout, |p| {
                p.opcode == Some(0x47)
                    && decode_stop_move_loc(&p.body).is_ok_and(|(oid, ..)| oid == a_id)
            })
            .map_err(|e| fail_ev("run StopMove(0x47) missing", e))?;
        let run_ms = t_run.elapsed().as_secs_f64() * 1000.0;
        let (_, rx1, ry1, rz1) = decode_stop_move_loc(&stop_r.body).map_err(|e| fail_msg(format!("{e}")))?;
        let run_dist = (f64::from(rx1 - wx1)).hypot(f64::from(ry1 - wy1));
        let run_rate = run_dist / (run_ms / 1000.0);
        if walk_dist <= 5.0 || run_rate <= walk_rate * 1.15 {
            return Err(fail_ev(
                "walk/run live speed delta too small or inverted",
                format!(
                    "walk_dist={walk_dist:.1} ({walk_ms:.0}ms, {walk_rate:.1}u/s), run_dist={run_dist:.1} ({run_ms:.0}ms, {run_rate:.1}u/s), walk_spd={}, run_spd={}, wx1={wx1}, rx1={rx1}",
                    ui0.walk_spd, ui0.run_spd
                ),
            ));
        }

        // Mid-leg toggle emits WalkAndRun(0) cleanly while moving.
        let mm_seq = a.next_seq();
        a.move_to(rx1 - 800, ry1, rz1, rx1, ry1, rz1).map_err(fail_msg)?;
        let _ = a
            .wait_packet(mm_seq, timeout, |p| {
                p.opcode == Some(0x01)
                    && p.body.len() >= 5
                    && i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]) == a_id
            })
            .map_err(|e| fail_ev("mid-leg MoveToLocation(0x01) missing", e))?;
        let mid_seq = a.next_seq();
        a.action_use(0x01, false, false).map_err(fail_msg)?;
        let mid_wr = a
            .wait_packet(mid_seq, timeout, |p| {
                p.opcode == Some(0x2e)
                    && decode_walk_and_run(&p.body).is_ok_and(|(oid, m)| oid == a_id && m == 0)
            })
            .map_err(|e| fail_ev("mid-leg walk toggle WalkAndRun(0) missing", e))?;
        let _ = mid_wr;
        a.stop_move(rx1 + 5000, ry1, rz1, 0).map_err(fail_msg)?;
        a.action_use(0x01, false, false).map_err(fail_msg)?;
        a.pump(Duration::from_millis(120));

        Ok(format!(
            "walk/run toggle broadcast + CharInfo.running + speed delta verified (walk={walk_dist:.1}u vs run={run_dist:.1}u)"
        ))
    })();
    a.logout_graceful(Duration::from_secs(2));
    b.logout_graceful(Duration::from_secs(2));
    res
}

fn check_d9_social_emotes(
    game_port: u16,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let (mut a, ui0) = login_or_create_char(game_port, "headless_se1", "HeadlessSeOne", 10, timeout)
        .map_err(fail_msg)?;
    let (mut b, _) = login_or_create_char(game_port, "headless_se2", "HeadlessSeTwo", 0, timeout)
        .map_err(|e| {
            a.logout_graceful(Duration::from_secs(2));
            fail_msg(e)
        })?;
    let res = (|| -> Result<String, (String, Option<String>)> {
        let a_id = ui0.actor_id;
        admin_teleport_and_appear(&mut a, OPEN_FIELD_SPOT.0, OPEN_FIELD_SPOT.1, OPEN_FIELD_SPOT.2, timeout)
            .map_err(fail_msg)?;
        admin_teleport_and_appear(&mut b, OPEN_FIELD_SPOT.0 + 40, OPEN_FIELD_SPOT.1, OPEN_FIELD_SPOT.2, timeout)
            .map_err(fail_msg)?;
        b.pump(Duration::from_millis(200));

        // 1. Positive control: standing valid emote (12) broadcasts to self and viewer.
        let sa = a.next_seq();
        let sb = b.next_seq();
        a.social_action(12).map_err(fail_msg)?;
        let p_a = a
            .wait_packet(sa, timeout, |p| {
                p.opcode == Some(0x2d)
                    && decode_social_action(&p.body)
                        .is_ok_and(|s| s.object_id == a_id && s.action_id == 12)
            })
            .map_err(|e| fail_ev("self missing SocialAction(0x2d, 12)", e))?;
        let p_b = b
            .wait_packet(sb, timeout, |p| {
                p.opcode == Some(0x2d)
                    && decode_social_action(&p.body)
                        .is_ok_and(|s| s.object_id == a_id && s.action_id == 12)
            })
            .map_err(|e| fail_ev("viewer missing SocialAction(0x2d, 12)", e))?;
        let _ = (p_a, p_b);

        // 2. Invalid action IDs rejected with ActionFailed and zero broadcast.
        for bad in [-1, 0, 1, 15, 99] {
            let sa = a.next_seq();
            let sb = b.next_seq();
            a.social_action(bad).map_err(fail_msg)?;
            let _ = a
                .wait_packet(sa, timeout, |p| p.opcode == Some(0x25))
                .map_err(|e| fail_ev(format!("invalid SocialAction({bad}) missing ActionFailed"), e))?;
            b.pump(Duration::from_millis(120));
            if a.packets_from(sa).chain(b.packets_from(sb)).any(|p| p.opcode == Some(0x2d)) {
                return Err(fail_ev(
                    "invalid SocialAction unexpectedly broadcast 0x2d",
                    format!("action_id={bad}"),
                ));
            }
        }

        // 3. Seated posture restriction.
        let sit_seq = a.next_seq();
        a.change_wait_type(0).map_err(fail_msg)?;
        let _ = a
            .wait_packet(sit_seq, timeout, |p| p.opcode == Some(0x2f))
            .map_err(|e| fail_ev("sit ChangeWaitType(0x2f) missing", e))?;
        let sa = a.next_seq();
        let sb = b.next_seq();
        a.social_action(12).map_err(fail_msg)?;
        let _ = a
            .wait_packet(sa, timeout, |p| p.opcode == Some(0x25))
            .map_err(|e| fail_ev("seated SocialAction(12) missing ActionFailed", e))?;
        b.pump(Duration::from_millis(120));
        if a.packets_from(sa).chain(b.packets_from(sb)).any(|p| p.opcode == Some(0x2d)) {
            return Err(fail_msg("seated SocialAction unexpectedly broadcast 0x2d"));
        }
        let stand_seq = a.next_seq();
        a.change_wait_type(1).map_err(fail_msg)?;
        let _ = a
            .wait_packet(stand_seq, timeout, |p| p.opcode == Some(0x2f))
            .map_err(|e| fail_ev("stand ChangeWaitType(0x2f) missing", e))?;
        a.pump(Duration::from_millis(100));

        // 4. Moving restriction.
        let (x0, y0, z0) = OPEN_FIELD_SPOT;
        let mv_seq = a.next_seq();
        a.move_to(x0 + 900, y0, z0, x0, y0, z0).map_err(fail_msg)?;
        let _ = a
            .wait_packet(mv_seq, timeout, |p| {
                p.opcode == Some(0x01)
                    && p.body.len() >= 5
                    && i32::from_le_bytes([p.body[1], p.body[2], p.body[3], p.body[4]]) == a_id
            })
            .map_err(|e| fail_ev("MoveToLocation(0x01) missing before moving emote guard", e))?;
        let sa = a.next_seq();
        let sb = b.next_seq();
        a.social_action(12).map_err(fail_msg)?;
        a.pump(Duration::from_millis(150));
        b.pump(Duration::from_millis(150));
        if a.packets_from(sa).chain(b.packets_from(sb)).any(|p| p.opcode == Some(0x2d)) {
            return Err(fail_msg("moving SocialAction unexpectedly broadcast 0x2d"));
        }
        let stop_seq = a.next_seq();
        a.stop_move(x0 + 5000, y0, z0, 0).map_err(fail_msg)?;
        let _ = a.wait_packet(stop_seq, timeout, |p| {
            p.opcode == Some(0x47)
                && decode_stop_move_loc(&p.body).is_ok_and(|(oid, ..)| oid == a_id)
        });
        a.pump(Duration::from_millis(120));

        // 5. Combat/cast restriction: cast Wind Strike (1177) or Self Heal (1216) on self.
        let cast_seq = a.next_seq();
        a.skill_use(1216, false, false).map_err(fail_msg)?;
        let _ = a
            .wait_packet(cast_seq, timeout, |p| p.opcode == Some(0x48))
            .map_err(|e| fail_ev("Self Heal cast(0x48) did not start for busy emote guard", e))?;
        let sa = a.next_seq();
        let sb = b.next_seq();
        a.social_action(12).map_err(fail_msg)?;
        a.pump(Duration::from_millis(150));
        b.pump(Duration::from_millis(150));
        if a.packets_from(sa).chain(b.packets_from(sb)).any(|p| p.opcode == Some(0x2d)) {
            return Err(fail_msg("mid-cast SocialAction unexpectedly broadcast 0x2d"));
        }

        Ok("SocialAction(0x1b) standing broadcast + invalid/seated/moving/mid-cast guards verified".to_string())
    })();
    a.logout_graceful(Duration::from_secs(2));
    b.logout_graceful(Duration::from_secs(2));
    res
}

fn check_d9_block_list(
    game_port: u16,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let (mut a, ui_a) = login_or_create_char(game_port, "headless_bl1", "HeadlessBlOne", 0, timeout)
        .map_err(fail_msg)?;
    let (mut b, ui_b) = login_or_create_char(game_port, "headless_bl2", "HeadlessBlTwo", 0, timeout)
        .map_err(|e| {
            a.logout_graceful(Duration::from_secs(2));
            fail_msg(e)
        })?;
    let (mut c, _ui_c) = login_or_create_char(game_port, "headless_bl3", "HeadlessBlThree", 0, timeout)
        .map_err(|e| {
            a.logout_graceful(Duration::from_secs(2));
            b.logout_graceful(Duration::from_secs(2));
            fail_msg(e)
        })?;
    let mut a_slot = Some(a);
    let res = (|| -> Result<String, (String, Option<String>)> {
        let a = a_slot.as_mut().ok_or_else(|| fail_msg("missing client a"))?;
        let a_id = ui_a.actor_id;
        admin_teleport_and_appear(a, OPEN_FIELD_SPOT.0, OPEN_FIELD_SPOT.1, OPEN_FIELD_SPOT.2, timeout)
            .map_err(fail_msg)?;
        admin_teleport_and_appear(&mut b, OPEN_FIELD_SPOT.0 + 40, OPEN_FIELD_SPOT.1, OPEN_FIELD_SPOT.2, timeout)
            .map_err(fail_msg)?;
        admin_teleport_and_appear(&mut c, OPEN_FIELD_SPOT.0 - 40, OPEN_FIELD_SPOT.1, OPEN_FIELD_SPOT.2, timeout)
            .map_err(fail_msg)?;
        a.pump(Duration::from_millis(200));

        // Negative guards: self-block, unknown name, malformed action code.
        let wait_sysmsg = |cli: &mut C4WireClient, seq: u64, msg_id: i32, label: &str| -> Result<(), (String, Option<String>)> {
            let pkt = cli
                .wait_packet(seq, timeout, |p| {
                    p.opcode == Some(0x64)
                        && decode_system_message(&p.body).is_ok_and(|m| m.message_id == msg_id)
                })
                .map_err(|e| fail_ev(format!("{label}: missing SystemMessage({msg_id})"), e))?;
            let _ = pkt;
            Ok(())
        };
        let assert_no_snoop_d5 = |cli: &C4WireClient, label: &str| -> Result<(), (String, Option<String>)> {
            if cli.packet_log().iter().any(|p| p.opcode == Some(0xd5)) {
                return Err(fail_msg(format!("{label}: unexpected 0xd5 (Snoop collision) packet")));
            }
            Ok(())
        };

        for (kind, name) in [(0, Some("HeadlessBlOne")), (0, Some("NoSuchBlock999"))] {
            let s = a.next_seq();
            a.request_block(kind, name).map_err(fail_msg)?;
            let _ = a
                .wait_packet(s, timeout, |p| p.opcode == Some(0x25))
                .map_err(|e| fail_ev(format!("invalid RequestBlock({kind}, {name:?}) missing ActionFailed"), e))?;
            wait_sysmsg(a, s, 615, "invalid block")?;
        }
        let s = a.next_seq();
        a.request_block(99, None).map_err(fail_msg)?;
        let _ = a
            .wait_packet(s, timeout, |p| p.opcode == Some(0x25))
            .map_err(|e| fail_ev("malformed RequestBlock(99) missing ActionFailed", e))?;

        // Block b -> SystemMessage(617) + IgnoreList(613, 614, 490), zero 0xd5 packets.
        let s = a.next_seq();
        a.request_block(0, Some("HeadlessBlTwo")).map_err(fail_msg)?;
        wait_sysmsg(a, s, 617, "block added")?;
        let ls = a.next_seq();
        a.request_block(2, None).map_err(fail_msg)?;
        wait_sysmsg(a, ls, 613, "ignore list header")?;
        let line_pkt = a
            .wait_packet(ls, timeout, |p| {
                p.opcode == Some(0x64)
                    && decode_system_message(&p.body).is_ok_and(|m| m.message_id == 614)
            })
            .map_err(|e| fail_ev("ignore list missing entry SystemMessage(614)", e))?;
        let line_sm = decode_system_message(&line_pkt.body).map_err(|e| fail_msg(format!("{e}")))?;
        if !line_sm
            .params
            .iter()
            .any(|param| matches!(param, SysMsgParam::Text(name) if name == "HeadlessBlTwo"))
        {
            return Err(fail_ev("ignore list entry missing HeadlessBlTwo", format!("{line_sm:?}")));
        }
        wait_sysmsg(a, ls, 490, "ignore list footer")?;
        assert_no_snoop_d5(a, "after block")?;

        // Duplicate block rejected with ActionFailed + SystemMessage(615).
        let s = a.next_seq();
        a.request_block(0, Some("HeadlessBlTwo")).map_err(fail_msg)?;
        let _ = a
            .wait_packet(s, timeout, |p| p.opcode == Some(0x25))
            .map_err(|e| fail_ev("duplicate block missing ActionFailed", e))?;
        wait_sysmsg(a, s, 615, "duplicate block")?;

        // Whisper, party invite, trade request, and public chat (All/Shout/Trade) must be suppressed.
        let assert_suppressed = |sender: &mut C4WireClient, target: &mut C4WireClient, expect_msg_id: i32, tag: &str, label: &str| -> Result<(), (String, Option<String>)> {
            let ts = target.next_seq();
            let ss = sender.next_seq();
            sender.say("blocked tell", 2, Some("HeadlessBlOne")).map_err(fail_msg)?;
            let _ = sender
                .wait_packet(ss, timeout, |p| p.opcode == Some(0x25))
                .map_err(|e| fail_ev(format!("{label}: whisper not rejected"), e))?;
            let _ = sender
                .wait_packet(ss, timeout, |p| {
                    p.opcode == Some(0x64)
                        && decode_system_message(&p.body).is_ok_and(|m| m.message_id == expect_msg_id)
                })
                .map_err(|e| fail_ev(format!("{label}: whisper missing SystemMessage({expect_msg_id})"), e))?;
            let ss = sender.next_seq();
            sender.ask_for_team_up("HeadlessBlOne", 0).map_err(fail_msg)?;
            let _ = sender
                .wait_packet(ss, timeout, |p| p.opcode == Some(0x25))
                .map_err(|e| fail_ev(format!("{label}: party invite not rejected"), e))?;
            let ss = sender.next_seq();
            sender.trade_request(a_id).map_err(fail_msg)?;
            let _ = sender
                .wait_packet(ss, timeout, |p| p.opcode == Some(0x25))
                .map_err(|e| fail_ev(format!("{label}: trade request not rejected"), e))?;
            for kind in [0, 1, 8] {
                let text = format!("{tag}-pub-{kind}");
                let ss = sender.next_seq();
                sender.say(&text, kind, None).map_err(fail_msg)?;
                let _ = sender
                    .wait_packet(ss, timeout, |p| {
                        p.opcode == Some(0x4a)
                            && decode_speak(&p.body).is_ok_and(|sp| sp.kind == kind && sp.text == text)
                    })
                    .map_err(|e| fail_ev(format!("{label}: speaker missing own echo for kind {kind}"), e))?;
            }
            target.pump(Duration::from_millis(180));
            if target
                .packets_from(ts)
                .any(|p| matches!(p.opcode, Some(0x4a) | Some(0x39) | Some(0x5e)))
            {
                return Err(fail_msg(format!("{label}: blocked spam leaked to target")));
            }
            Ok(())
        };
        assert_suppressed(&mut b, a, 619, "ind", "individual block")?;

        // Relog persistence check.
        a_slot
            .take()
            .ok_or_else(|| fail_msg("missing client a before relog"))?
            .logout_graceful(Duration::from_secs(2));
        let (mut a2, _) = login_or_create_char(game_port, "headless_bl1", "HeadlessBlOne", 0, timeout)
            .map_err(fail_msg)?;
        admin_teleport_and_appear(&mut a2, OPEN_FIELD_SPOT.0, OPEN_FIELD_SPOT.1, OPEN_FIELD_SPOT.2, timeout)
            .map_err(fail_msg)?;
        let ls = a2.next_seq();
        a2.request_block(2, None).map_err(fail_msg)?;
        wait_sysmsg(&mut a2, ls, 613, "relog ignore list header")?;
        let l_pkt = a2
            .wait_packet(ls, timeout, |p| {
                p.opcode == Some(0x64)
                    && decode_system_message(&p.body).is_ok_and(|m| m.message_id == 614)
            })
            .map_err(|e| fail_ev("block did not persist across relog", e))?;
        let l_sm = decode_system_message(&l_pkt.body).map_err(|e| fail_msg(format!("{e}")))?;
        if !l_sm
            .params
            .iter()
            .any(|param| matches!(param, SysMsgParam::Text(name) if name == "HeadlessBlTwo"))
        {
            a_slot = Some(a2);
            return Err(fail_ev("block did not persist HeadlessBlTwo across relog", format!("{l_sm:?}")));
        }
        wait_sysmsg(&mut a2, ls, 490, "relog ignore list footer")?;
        assert_no_snoop_d5(&a2, "after relog")?;
        // Reset b's flood window before verifying suppression after relog + delivery after unblock.
        std::thread::sleep(Duration::from_millis(2100));
        assert_suppressed(&mut b, &mut a2, 619, "relog", "after relog")?;

        // Unblock b -> SystemMessage(618), empty IgnoreList (613 -> 490 with no 614), duplicate fails with 616.
        let us = a2.next_seq();
        a2.request_block(1, Some("HeadlessBlTwo")).map_err(fail_msg)?;
        wait_sysmsg(&mut a2, us, 618, "unblock removed")?;
        let ls = a2.next_seq();
        a2.request_block(2, None).map_err(fail_msg)?;
        wait_sysmsg(&mut a2, ls, 613, "empty ignore list header")?;
        wait_sysmsg(&mut a2, ls, 490, "empty ignore list footer")?;
        if a2.packets_from(ls).any(|p| {
            p.opcode == Some(0x64)
                && decode_system_message(&p.body).is_ok_and(|m| m.message_id == 614)
        }) {
            a_slot = Some(a2);
            return Err(fail_msg("ignore list non-empty after unblock"));
        }
        let us = a2.next_seq();
        a2.request_block(1, Some("HeadlessBlTwo")).map_err(fail_msg)?;
        let _ = a2
            .wait_packet(us, timeout, |p| p.opcode == Some(0x25))
            .map_err(|e| fail_ev("duplicate unblock missing ActionFailed", e))?;
        wait_sysmsg(&mut a2, us, 616, "duplicate unblock")?;
        assert_no_snoop_d5(&a2, "after unblock")?;

        // Reset b's flood window so whisper + All/Shout/Trade positive controls never hit flood guard.
        std::thread::sleep(Duration::from_millis(2100));
        let ta = a2.next_seq();
        b.say("unblocked tell", 2, Some("HeadlessBlOne")).map_err(fail_msg)?;
        let tell = a2
            .wait_packet(ta, timeout, |p| p.opcode == Some(0x4a))
            .map_err(|e| fail_ev("unblocked whisper failed", e))?;
        let sp = decode_speak(&tell.body).map_err(|e| fail_msg(format!("{e}")))?;
        if sp.kind != 2 || sp.text != "unblocked tell" {
            a_slot = Some(a2);
            return Err(fail_ev("unblocked whisper payload mismatch", format!("{sp:?}")));
        }
        for kind in [0, 1, 8] {
            let text = format!("unblk-pub-{kind}");
            let ta = a2.next_seq();
            b.say(&text, kind, None).map_err(fail_msg)?;
            let _ = a2
                .wait_packet(ta, timeout, |p| {
                    p.opcode == Some(0x4a)
                        && decode_speak(&p.body).is_ok_and(|s| s.kind == kind && s.text == text)
                })
                .map_err(|e| fail_ev(format!("unblocked public chat kind {kind} failed"), e))?;
        }
        let ta = a2.next_seq();
        b.ask_for_team_up("HeadlessBlOne", 0).map_err(fail_msg)?;
        let _ = a2
            .wait_packet(ta, timeout, |p| p.opcode == Some(0x39))
            .map_err(|e| fail_ev("unblocked party invite failed", e))?;
        a2.answer_for_team_up(0).map_err(fail_msg)?;
        b.pump(Duration::from_millis(120));
        let ta = a2.next_seq();
        b.trade_request(a_id).map_err(fail_msg)?;
        let _ = a2
            .wait_packet(ta, timeout, |p| p.opcode == Some(0x5e))
            .map_err(|e| fail_ev("unblocked trade request failed", e))?;
        a2.answer_trade_request(0).map_err(fail_msg)?;
        b.pump(Duration::from_millis(120));

        // AllBlock (3) -> SystemMessage(177) + EtcStatusUpdate.msg_refusal == 1, suppresses c (incl. public chat), persists across relog; AllUnblock (4) restores.
        let abs = a2.next_seq();
        a2.request_block(3, None).map_err(fail_msg)?;
        wait_sysmsg(&mut a2, abs, 177, "all_block on")?;
        let etc1 = a2
            .wait_packet(abs, timeout, |p| p.opcode == Some(0xf3))
            .map_err(|e| fail_ev("AllBlock missing EtcStatusUpdate(0xf3)", e))?;
        let e1 = decode_etc_status_update(&etc1.body).map_err(|e| fail_msg(format!("{e}")))?;
        if e1[2] != 1 {
            a_slot = Some(a2);
            return Err(fail_ev("AllBlock did not set msg_refusal=1", format!("{e1:?}")));
        }
        assert_suppressed(&mut c, &mut a2, 176, "allblk", "all_block")?;
        a2.logout_graceful(Duration::from_secs(2));
        let (mut a3, _) = login_or_create_char(game_port, "headless_bl1", "HeadlessBlOne", 0, timeout)
            .map_err(fail_msg)?;
        admin_teleport_and_appear(&mut a3, OPEN_FIELD_SPOT.0, OPEN_FIELD_SPOT.1, OPEN_FIELD_SPOT.2, timeout)
            .map_err(fail_msg)?;
        let login_etc = a3
            .packet_log()
            .iter()
            .find(|p| p.opcode == Some(0xf3))
            .and_then(|p| decode_etc_status_update(&p.body).ok());
        if login_etc.map(|e| e[2]) != Some(1) {
            a_slot = Some(a3);
            return Err(fail_ev("AllBlock msg_refusal did not persist across relog", format!("{login_etc:?}")));
        }
        let aus = a3.next_seq();
        a3.request_block(4, None).map_err(fail_msg)?;
        wait_sysmsg(&mut a3, aus, 178, "all_block off")?;
        let etc0 = a3
            .wait_packet(aus, timeout, |p| p.opcode == Some(0xf3))
            .map_err(|e| fail_ev("AllUnblock missing EtcStatusUpdate(0xf3)", e))?;
        let e0 = decode_etc_status_update(&etc0.body).map_err(|e| fail_msg(format!("{e}")))?;
        if e0[2] != 0 {
            a_slot = Some(a3);
            return Err(fail_ev("AllUnblock did not clear msg_refusal", format!("{e0:?}")));
        }
        assert_no_snoop_d5(&a3, "after all_unblock")?;
        std::thread::sleep(Duration::from_millis(2100));
        let ta = a3.next_seq();
        c.say("after all_unblock", 2, Some("HeadlessBlOne")).map_err(fail_msg)?;
        let _ = a3
            .wait_packet(ta, timeout, |p| p.opcode == Some(0x4a))
            .map_err(|e| fail_ev("whisper failed after AllUnblock", e))?;
        for kind in [0, 1, 8] {
            let text = format!("allunblk-pub-{kind}");
            let ta = a3.next_seq();
            c.say(&text, kind, None).map_err(fail_msg)?;
            let _ = a3
                .wait_packet(ta, timeout, |p| {
                    p.opcode == Some(0x4a)
                        && decode_speak(&p.body).is_ok_and(|s| s.kind == kind && s.text == text)
                })
                .map_err(|e| fail_ev(format!("public chat kind {kind} failed after AllUnblock"), e))?;
        }
        a_slot = Some(a3);
        let _ = ui_b;
        Ok("RequestBlock(0xa0) C4 SystemMessage(613-619,176-178,490) + EtcStatusUpdate(0xf3) + relog + whisper/party/trade/public-chat suppression (zero 0xd5) verified".to_string())
    })();
    if let Some(mut a) = a_slot {
        a.logout_graceful(Duration::from_secs(2));
    }
    b.logout_graceful(Duration::from_secs(2));
    c.logout_graceful(Duration::from_secs(2));
    res
}

fn check_d9_friend_list(
    game_port: u16,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let (mut a, ui_a) = login_or_create_char(game_port, "headless_fr1", "HeadlessFrOne", 0, timeout)
        .map_err(fail_msg)?;
    let (b, ui_b) = login_or_create_char(game_port, "headless_fr2", "HeadlessFrTwo", 0, timeout)
        .map_err(|e| {
            a.logout_graceful(Duration::from_secs(2));
            fail_msg(e)
        })?;
    let mut a_slot = Some(a);
    let mut b_slot = Some(b);
    let res = (|| -> Result<String, (String, Option<String>)> {
        let a_id = ui_a.actor_id;
        let b_id = ui_b.actor_id;
        let a = a_slot.as_mut().ok_or_else(|| fail_msg("missing client a"))?;
        let b = b_slot.as_mut().ok_or_else(|| fail_msg("missing client b"))?;

        let wait_sysmsg = |cli: &mut C4WireClient, seq: u64, msg_id: i32, label: &str| -> Result<(), (String, Option<String>)> {
            let _ = cli
                .wait_packet(seq, timeout, |p| {
                    p.opcode == Some(0x64)
                        && decode_system_message(&p.body).is_ok_and(|m| m.message_id == msg_id)
                })
                .map_err(|e| fail_ev(format!("{label}: missing SystemMessage({msg_id})"), e))?;
            Ok(())
        };
        let assert_no_custom_friend_opcodes = |cli: &C4WireClient, label: &str| -> Result<(), (String, Option<String>)> {
            if cli
                .packet_log()
                .iter()
                .any(|p| matches!(p.opcode, Some(0x77) | Some(0xfc)))
            {
                return Err(fail_msg(format!("{label}: unexpected legacy 0x77/0xfc packet")));
            }
            Ok(())
        };

        // Negative guards: self invite (165) and unknown player (170).
        for (bad, expect_msg) in [("HeadlessFrOne", 165), ("NoSuchFriend999", 170)] {
            let s = a.next_seq();
            a.friend_invite(bad).map_err(fail_msg)?;
            let _ = a
                .wait_packet(s, timeout, |p| p.opcode == Some(0x25))
                .map_err(|e| fail_ev(format!("invalid friend_invite({bad}) missing ActionFailed"), e))?;
            wait_sysmsg(a, s, expect_msg, &format!("invalid friend_invite({bad})"))?;
        }

        // Invite and decline: AskJoinFriend(0x7d) carries (name, 0) + SystemMessage(168); decline emits 526.
        let sb = b.next_seq();
        let sa = a.next_seq();
        a.friend_invite("HeadlessFrTwo").map_err(fail_msg)?;
        let inv = b
            .wait_packet(sb, timeout, |p| p.opcode == Some(0x7d))
            .map_err(|e| fail_ev("target missing AskJoinFriend(0x7d)", e))?;
        if decode_friend_recv_request(&inv.body).map_err(|e| fail_msg(format!("{e}")))?
            != ("HeadlessFrOne".to_string(), 0)
        {
            return Err(fail_msg("AskJoinFriend(0x7d) payload mismatch (expected name + trailing 0)"));
        }
        wait_sysmsg(b, sb, 168, "friend request received")?;
        b.answer_friend_invite(0).map_err(fail_msg)?;
        wait_sysmsg(a, sa, 526, "friend invite declined")?;
        let ls = a.next_seq();
        a.request_friend_list().map_err(fail_msg)?;
        wait_sysmsg(a, ls, 487, "empty friend list header")?;
        wait_sysmsg(a, ls, 490, "empty friend list footer")?;
        let lp = a.wait_packet(ls, timeout, |p| p.opcode == Some(0xfa)).map_err(fail_msg)?;
        if !decode_friend_list(&lp.body).map_err(|e| fail_msg(format!("{e}")))?.is_empty() {
            return Err(fail_msg("FriendList non-empty after decline"));
        }

        // Invite and accept -> SystemMessage(132) + C4 FriendList(0xfa) to both.
        let sb = b.next_seq();
        let sa = a.next_seq();
        a.friend_invite("HeadlessFrTwo").map_err(fail_msg)?;
        let _ = b.wait_packet(sb, timeout, |p| p.opcode == Some(0x7d)).map_err(fail_msg)?;
        let sb_ans = b.next_seq();
        b.answer_friend_invite(1).map_err(fail_msg)?;
        wait_sysmsg(a, sa, 132, "requestor friend added")?;
        wait_sysmsg(b, sb_ans, 132, "target friend added")?;
        let fl_a0 = a.wait_packet(sa, timeout, |p| p.opcode == Some(0xfa)).map_err(fail_msg)?;
        let fl_b0 = b.wait_packet(sb_ans, timeout, |p| p.opcode == Some(0xfa)).map_err(fail_msg)?;
        if decode_friend_list(&fl_a0.body).map_err(|e| fail_msg(format!("{e}")))?
            != vec![(b_id, "HeadlessFrTwo".to_string(), true)]
            || decode_friend_list(&fl_b0.body).map_err(|e| fail_msg(format!("{e}")))?
                != vec![(a_id, "HeadlessFrOne".to_string(), true)]
        {
            return Err(fail_msg("FriendList(0xfa) mismatch on accept"));
        }

        let ls_a = a.next_seq();
        a.request_friend_list().map_err(fail_msg)?;
        wait_sysmsg(a, ls_a, 487, "a friend list header")?;
        wait_sysmsg(a, ls_a, 488, "a friend online line")?;
        wait_sysmsg(a, ls_a, 490, "a friend list footer")?;
        let fl_a = a.wait_packet(ls_a, timeout, |p| p.opcode == Some(0xfa)).map_err(fail_msg)?;
        let rows_a = decode_friend_list(&fl_a.body).map_err(|e| fail_msg(format!("{e}")))?;
        if rows_a != vec![(b_id, "HeadlessFrTwo".to_string(), true)] {
            return Err(fail_ev("a FriendList mismatch after accept", format!("{rows_a:?}")));
        }

        // Duplicate invite rejected with ActionFailed + SystemMessage(167).
        let s = a.next_seq();
        a.friend_invite("HeadlessFrTwo").map_err(fail_msg)?;
        let _ = a
            .wait_packet(s, timeout, |p| p.opcode == Some(0x25))
            .map_err(|e| fail_ev("duplicate friend invite missing ActionFailed", e))?;
        wait_sysmsg(a, s, 167, "duplicate friend invite")?;

        // Offline notification when b logs out -> SystemMessage(489) + FriendList(0xfa) offline.
        let sa = a.next_seq();
        let mut b_old = b_slot
            .take()
            .ok_or_else(|| fail_msg("missing client b before logout"))?;
        assert_no_custom_friend_opcodes(&b_old, "b before logout")?;
        b_old.logout_graceful(Duration::from_secs(2));
        wait_sysmsg(a, sa, 489, "friend offline notice")?;
        let off_list = a
            .wait_packet(sa, timeout, |p| p.opcode == Some(0xfa))
            .map_err(|e| fail_ev("missing offline FriendList(0xfa)", e))?;
        if decode_friend_list(&off_list.body).map_err(|e| fail_msg(format!("{e}")))?
            != vec![(b_id, "HeadlessFrTwo".to_string(), false)]
        {
            return Err(fail_msg("offline FriendList(0xfa) mismatch"));
        }

        // Relog a -> FriendList still persists b (offline).
        let mut a_old = a_slot
            .take()
            .ok_or_else(|| fail_msg("missing client a before relog"))?;
        assert_no_custom_friend_opcodes(&a_old, "a before relog")?;
        a_old.logout_graceful(Duration::from_secs(2));
        let (mut a2, _) = login_or_create_char(game_port, "headless_fr1", "HeadlessFrOne", 0, timeout)
            .map_err(fail_msg)?;
        let ls = a2.next_seq();
        a2.request_friend_list().map_err(fail_msg)?;
        wait_sysmsg(&mut a2, ls, 487, "relog friend list header")?;
        wait_sysmsg(&mut a2, ls, 489, "relog friend offline line")?;
        wait_sysmsg(&mut a2, ls, 490, "relog friend list footer")?;
        let fl_off = a2.wait_packet(ls, timeout, |p| p.opcode == Some(0xfa)).map_err(fail_msg)?;
        let rows_off = decode_friend_list(&fl_off.body).map_err(|e| fail_msg(format!("{e}")))?;
        if rows_off != vec![(b_id, "HeadlessFrTwo".to_string(), false)] {
            a_slot = Some(a2);
            return Err(fail_ev("FriendList did not persist offline friend across relog", format!("{rows_off:?}")));
        }

        // Online notification when b logs back in -> SystemMessage(503) + FriendList(0xfa) online.
        let sa = a2.next_seq();
        let (b2, _) = login_or_create_char(game_port, "headless_fr2", "HeadlessFrTwo", 0, timeout)
            .map_err(|e| {
                a2.logout_graceful(Duration::from_secs(2));
                fail_msg(e)
            })?;
        b_slot = Some(b2);
        wait_sysmsg(&mut a2, sa, 503, "friend logged in notice")?;
        let on_list = a2
            .wait_packet(sa, timeout, |p| p.opcode == Some(0xfa))
            .map_err(|e| fail_ev("missing online FriendList(0xfa)", e))?;
        if decode_friend_list(&on_list.body).map_err(|e| fail_msg(format!("{e}")))?
            != vec![(b_id, "HeadlessFrTwo".to_string(), true)]
        {
            a_slot = Some(a2);
            return Err(fail_msg("online FriendList(0xfa) mismatch"));
        }

        // Remove friend -> SystemMessage(133)/(481) + empty FriendList(0xfa) + relog persistence.
        let sa = a2.next_seq();
        let sb = b_slot
            .as_mut()
            .ok_or_else(|| fail_msg("missing client b before remove"))?
            .next_seq();
        a2.friend_del("HeadlessFrTwo").map_err(fail_msg)?;
        wait_sysmsg(&mut a2, sa, 133, "friend removed self")?;
        let fa_del = a2.wait_packet(sa, timeout, |p| p.opcode == Some(0xfa)).map_err(fail_msg)?;
        let b_ref = b_slot
            .as_mut()
            .ok_or_else(|| fail_msg("missing client b waiting for FriendList"))?;
        wait_sysmsg(b_ref, sb, 481, "friend deleted peer")?;
        let fb_del = b_ref.wait_packet(sb, timeout, |p| p.opcode == Some(0xfa)).map_err(fail_msg)?;
        assert_no_custom_friend_opcodes(b_ref, "b after remove")?;
        if !decode_friend_list(&fa_del.body).map_err(|e| fail_msg(format!("{e}")))?.is_empty()
            || !decode_friend_list(&fb_del.body).map_err(|e| fail_msg(format!("{e}")))?.is_empty()
        {
            a_slot = Some(a2);
            return Err(fail_msg("FriendList non-empty after remove"));
        }
        let sa = a2.next_seq();
        a2.friend_del("HeadlessFrTwo").map_err(fail_msg)?;
        let _ = a2
            .wait_packet(sa, timeout, |p| p.opcode == Some(0x25))
            .map_err(|e| fail_ev("duplicate friend_del missing ActionFailed", e))?;
        wait_sysmsg(&mut a2, sa, 171, "duplicate friend_del")?;
        assert_no_custom_friend_opcodes(&a2, "a2 before final relog")?;
        a2.logout_graceful(Duration::from_secs(2));
        let (mut a3, _) = login_or_create_char(game_port, "headless_fr1", "HeadlessFrOne", 0, timeout)
            .map_err(fail_msg)?;
        let ls = a3.next_seq();
        a3.request_friend_list().map_err(fail_msg)?;
        wait_sysmsg(&mut a3, ls, 487, "final friend list header")?;
        wait_sysmsg(&mut a3, ls, 490, "final friend list footer")?;
        let fl_end = a3.wait_packet(ls, timeout, |p| p.opcode == Some(0xfa)).map_err(fail_msg)?;
        if !decode_friend_list(&fl_end.body).map_err(|e| fail_msg(format!("{e}")))?.is_empty() {
            a_slot = Some(a3);
            return Err(fail_msg("removed friend reappeared after relog"));
        }
        assert_no_custom_friend_opcodes(&a3, "a3 final")?;
        a_slot = Some(a3);

        Ok("FriendList(0x5e-0x61) C4 Protocol 656 AskJoinFriend(0x7d) + FriendList(0xfa) + SystemMessage(132/133/165/167/168/170/171/481/487-490/503/526) + zero 0x77/0xfc verified".to_string())
    })();
    if let Some(mut a) = a_slot {
        a.logout_graceful(Duration::from_secs(2));
    }
    if let Some(mut b) = b_slot {
        b.logout_graceful(Duration::from_secs(2));
    }
    res
}

fn check_d9_evaluate_recommend(
    game_port: u16,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let (mut a, ui_a) = login_or_create_char(game_port, "headless_rc1", "HeadlessRcOne", 0, timeout)
        .map_err(fail_msg)?;
    let (mut b, ui_b) = login_or_create_char(game_port, "headless_rc2", "HeadlessRcTwo", 0, timeout)
        .map_err(|e| { a.logout_graceful(Duration::from_secs(2)); fail_msg(e) })?;
    let (mut c, ui_c) = login_or_create_char(game_port, "headless_rc3", "HeadlessRcThree", 0, timeout)
        .map_err(|e| { a.logout_graceful(Duration::from_secs(2)); b.logout_graceful(Duration::from_secs(2)); fail_msg(e) })?;
    let (mut d, ui_d) = login_or_create_char(game_port, "headless_rc4", "HeadlessRcFour", 0, timeout)
        .map_err(|e| { a.logout_graceful(Duration::from_secs(2)); b.logout_graceful(Duration::from_secs(2)); c.logout_graceful(Duration::from_secs(2)); fail_msg(e) })?;
    let (mut e_cli, ui_e) = login_or_create_char(game_port, "headless_rc5", "HeadlessRcFive", 0, timeout)
        .map_err(|err| { a.logout_graceful(Duration::from_secs(2)); b.logout_graceful(Duration::from_secs(2)); c.logout_graceful(Duration::from_secs(2)); d.logout_graceful(Duration::from_secs(2)); fail_msg(err) })?;
    let mut a_slot = Some(a);
    let mut b_slot = Some(b);
    let res = (|| -> Result<String, (String, Option<String>)> {
        let a = a_slot.as_mut().ok_or_else(|| fail_msg("missing client a"))?;
        let b = b_slot.as_mut().ok_or_else(|| fail_msg("missing client b"))?;
        let (x0, y0, z0) = OPEN_FIELD_SPOT;
        admin_teleport_and_appear(a, x0, y0, z0, timeout).map_err(fail_msg)?;
        admin_teleport_and_appear(b, x0 + 30, y0, z0, timeout).map_err(fail_msg)?;
        admin_teleport_and_appear(&mut c, x0 - 30, y0, z0, timeout).map_err(fail_msg)?;
        admin_teleport_and_appear(&mut d, x0, y0 + 30, z0, timeout).map_err(fail_msg)?;
        admin_teleport_and_appear(&mut e_cli, x0, y0 - 30, z0, timeout).map_err(fail_msg)?;
        a.pump(Duration::from_millis(200));

        // 1. Level < 10 guard (898).
        select_target(a, ui_b.actor_id, x0 + 30, y0, z0, timeout).map_err(fail_msg)?;
        let s = a.next_seq();
        a.recommend(ui_b.actor_id).map_err(fail_msg)?;
        let _ = a.wait_packet(s, timeout, |p| p.opcode == Some(0x25)).map_err(fail_msg)?;
        let msg = a.wait_packet(s, timeout, |p| p.opcode == Some(0x64)).map_err(fail_msg)?;
        if decode_system_message(&msg.body).map_err(|err| fail_msg(format!("{err}")))?.message_id != 898 {
            return Err(fail_msg("Lv1 recommend did not emit SystemMessage(898)"));
        }

        // 2. Raise a to Lv10 -> rec_remain == 3.
        admin_set_level(a, 10, timeout).map_err(fail_msg)?;
        let ui10 = latest_user_info_for(a, ui_a.actor_id, 0)
            .ok_or_else(|| fail_msg("missing UserInfo after Lv10"))?;
        if ui10.rec_remain != 3 {
            return Err(fail_ev("Lv10 rec_remain != 3", format!("got {}", ui10.rec_remain)));
        }

        // 3. Invalid target (144) and self-eval (829).
        let s = a.next_seq();
        a.recommend(123).map_err(fail_msg)?;
        let _ = a.wait_packet(s, timeout, |p| p.opcode == Some(0x25)).map_err(fail_msg)?;
        let m144 = a.wait_packet(s, timeout, |p| p.opcode == Some(0x64)).map_err(fail_msg)?;
        if decode_system_message(&m144.body).map_err(|err| fail_msg(format!("{err}")))?.message_id != 144 {
            return Err(fail_msg("invalid target recommend did not emit SystemMessage(144)"));
        }
        let s = a.next_seq();
        a.recommend(ui_a.actor_id).map_err(fail_msg)?;
        let _ = a.wait_packet(s, timeout, |p| p.opcode == Some(0x25)).map_err(fail_msg)?;
        let m829 = a.wait_packet(s, timeout, |p| p.opcode == Some(0x64)).map_err(fail_msg)?;
        if decode_system_message(&m829.body).map_err(|err| fail_msg(format!("{err}")))?.message_id != 829 {
            return Err(fail_msg("self recommend did not emit SystemMessage(829)"));
        }

        // 4. Positive recommend: a -> b.
        select_target(a, ui_b.actor_id, x0 + 30, y0, z0, timeout).map_err(fail_msg)?;
        let sa = a.next_seq();
        let sb = b.next_seq();
        a.recommend(ui_b.actor_id).map_err(fail_msg)?;
        let sm_a = a.wait_packet(sa, timeout, |p| p.opcode == Some(0x64)).map_err(fail_msg)?;
        let sm_b = b.wait_packet(sb, timeout, |p| p.opcode == Some(0x64)).map_err(fail_msg)?;
        if decode_system_message(&sm_a.body).map_err(|err| fail_msg(format!("{err}")))?.message_id != 830
            || decode_system_message(&sm_b.body).map_err(|err| fail_msg(format!("{err}")))?.message_id != 831
        {
            return Err(fail_msg("valid recommend missing SystemMessage 830/831"));
        }
        let ui_a1 = a
            .wait_packet(sa, timeout, |p| p.opcode == Some(0x04))
            .and_then(|p| decode_user_info(&p.body).map_err(|err| format!("{err}")))
            .map_err(fail_msg)?;
        let ui_b1 = b
            .wait_packet(sb, timeout, |p| p.opcode == Some(0x04))
            .and_then(|p| decode_user_info(&p.body).map_err(|err| format!("{err}")))
            .map_err(fail_msg)?;
        let ci_b1 = a
            .wait_packet(sa, timeout, |p| {
                p.opcode == Some(0x03)
                    && decode_char_info(&p.body).is_ok_and(|ci| ci.actor_id == ui_b.actor_id)
            })
            .and_then(|p| decode_char_info(&p.body).map_err(|err| format!("{err}")))
            .map_err(fail_msg)?;
        if ui_a1.rec_remain != 2 || ui_b1.eval_score != 1 || ci_b1.eval_score != 1 {
            return Err(fail_ev(
                "recommend score/remain mismatch",
                format!(
                    "a.rec_remain={}, b.eval_score={}, b_charinfo.eval_score={}",
                    ui_a1.rec_remain, ui_b1.eval_score, ci_b1.eval_score
                ),
            ));
        }

        // 5. Duplicate same-day guard (832).
        let s = a.next_seq();
        a.recommend(ui_b.actor_id).map_err(fail_msg)?;
        let _ = a.wait_packet(s, timeout, |p| p.opcode == Some(0x25)).map_err(fail_msg)?;
        let m832 = a.wait_packet(s, timeout, |p| p.opcode == Some(0x64)).map_err(fail_msg)?;
        if decode_system_message(&m832.body).map_err(|err| fail_msg(format!("{err}")))?.message_id != 832 {
            return Err(fail_msg("duplicate recommend did not emit SystemMessage(832)"));
        }

        // 6. Exhaust daily limit (3 -> 1 -> 0), then 4th target fails with 833.
        for (tid, (tx, ty, tz), exp_rem) in [
            (ui_c.actor_id, (x0 - 30, y0, z0), 1i16),
            (ui_d.actor_id, (x0, y0 + 30, z0), 0i16),
        ] {
            select_target(a, tid, tx, ty, tz, timeout).map_err(fail_msg)?;
            let s = a.next_seq();
            a.recommend(tid).map_err(fail_msg)?;
            let ui_now = a
                .wait_packet(s, timeout, |p| p.opcode == Some(0x04))
                .and_then(|p| decode_user_info(&p.body).map_err(|err| format!("{err}")))
                .map_err(fail_msg)?;
            if ui_now.rec_remain != exp_rem {
                return Err(fail_ev("rec_remain mismatch", format!("got {}, expected {exp_rem}", ui_now.rec_remain)));
            }
        }
        select_target(a, ui_e.actor_id, x0, y0 - 30, z0, timeout).map_err(fail_msg)?;
        let s = a.next_seq();
        a.recommend(ui_e.actor_id).map_err(fail_msg)?;
        let _ = a.wait_packet(s, timeout, |p| p.opcode == Some(0x25)).map_err(fail_msg)?;
        let m833 = a.wait_packet(s, timeout, |p| p.opcode == Some(0x64)).map_err(fail_msg)?;
        if decode_system_message(&m833.body).map_err(|err| fail_msg(format!("{err}")))?.message_id != 833 {
            return Err(fail_msg("exhausted recommend did not emit SystemMessage(833)"));
        }

        // 7. Relog persistence.
        a_slot
            .take()
            .ok_or_else(|| fail_msg("missing client a before relog"))?
            .logout_graceful(Duration::from_secs(2));
        b_slot
            .take()
            .ok_or_else(|| fail_msg("missing client b before relog"))?
            .logout_graceful(Duration::from_secs(2));
        let (a2, ui_a2) = login_or_create_char(game_port, "headless_rc1", "HeadlessRcOne", 0, timeout)
            .map_err(fail_msg)?;
        a_slot = Some(a2);
        let (b2, ui_b2) = login_or_create_char(game_port, "headless_rc2", "HeadlessRcTwo", 0, timeout)
            .map_err(fail_msg)?;
        b_slot = Some(b2);
        if ui_a2.rec_remain != 0 || ui_b2.eval_score != 1 {
            return Err(fail_ev(
                "recommend state did not persist across relog",
                format!("a.rec_remain={}, b.eval_score={}", ui_a2.rec_remain, ui_b2.eval_score),
            ));
        }

        Ok("Recommend(0xb9) level/invalid/self/duplicate/exhausted guards + UserInfo/CharInfo/relog verified (daily rollover unit-tested)".to_string())
    })();
    if let Some(mut a) = a_slot { a.logout_graceful(Duration::from_secs(2)); }
    if let Some(mut b) = b_slot { b.logout_graceful(Duration::from_secs(2)); }
    c.logout_graceful(Duration::from_secs(2));
    d.logout_graceful(Duration::from_secs(2));
    e_cli.logout_graceful(Duration::from_secs(2));
    res
}

fn check_d9_chat_channels_all(
    game_port: u16,
    timeout: Duration,
) -> Result<String, (String, Option<String>)> {
    let (mut a, ui_a) = login_or_create_char(game_port, "headless_ch1", "HeadlessChOne", 0, timeout)
        .map_err(fail_msg)?;
    let (mut b, ui_b) = login_or_create_char(game_port, "headless_ch2", "HeadlessChTwo", 0, timeout)
        .map_err(|e| { a.logout_graceful(Duration::from_secs(2)); fail_msg(e) })?;
    let (mut c, _ui_c) = login_or_create_char(game_port, "headless_ch3", "HeadlessChThree", 0, timeout)
        .map_err(|e| { a.logout_graceful(Duration::from_secs(2)); b.logout_graceful(Duration::from_secs(2)); fail_msg(e) })?;
    let res = (|| -> Result<String, (String, Option<String>)> {
        let (x0, y0, z0) = OPEN_FIELD_SPOT;
        admin_teleport_and_appear(&mut a, x0, y0, z0, timeout).map_err(fail_msg)?;
        admin_teleport_and_appear(&mut b, x0 + 40, y0, z0, timeout).map_err(fail_msg)?;
        admin_teleport_and_appear(&mut c, 149_000, 46_725, -3_413, timeout).map_err(fail_msg)?;
        a.pump(Duration::from_millis(200));

        // 1. All (0): range-scoped to near players only.
        let sa = a.next_seq();
        let sb = b.next_seq();
        let sc = c.next_seq();
        a.say("all-local", 0, None).map_err(fail_msg)?;
        let _ = a.wait_packet(sa, timeout, |p| p.opcode == Some(0x4a) && decode_speak(&p.body).is_ok_and(|s| s.kind == 0 && s.text == "all-local")).map_err(fail_msg)?;
        let _ = b.wait_packet(sb, timeout, |p| p.opcode == Some(0x4a) && decode_speak(&p.body).is_ok_and(|s| s.kind == 0 && s.text == "all-local")).map_err(fail_msg)?;
        c.pump(Duration::from_millis(150));
        if c.packets_from(sc).any(|p| p.opcode == Some(0x4a) && decode_speak(&p.body).is_ok_and(|s| s.text == "all-local")) {
            return Err(fail_msg("CHAT_ALL leaked beyond AOI range"));
        }

        // 2. Shout (1) & Trade (8): global delivery.
        for (kind, text) in [(1, "shout-global"), (8, "trade-global")] {
            let sa = a.next_seq();
            let sb = b.next_seq();
            let sc = c.next_seq();
            a.say(text, kind, None).map_err(fail_msg)?;
            for (label, cli, sq) in [("self", &mut a, sa), ("near", &mut b, sb), ("far", &mut c, sc)] {
                let _ = cli
                    .wait_packet(sq, timeout, |p| {
                        p.opcode == Some(0x4a)
                            && decode_speak(&p.body).is_ok_and(|s| s.kind == kind && s.text == text)
                    })
                    .map_err(|e| fail_ev(format!("chat kind {kind} missing on {label}"), e))?;
            }
        }

        // 3. Whisper (2): target + echo, no leak to c, empty/offline rejected.
        let sa = a.next_seq();
        let sb = b.next_seq();
        let sc = c.next_seq();
        a.say("secret-hi", 2, Some("HeadlessChTwo")).map_err(fail_msg)?;
        let echo = a.wait_packet(sa, timeout, |p| p.opcode == Some(0x4a)).map_err(fail_msg)?;
        let got = b.wait_packet(sb, timeout, |p| p.opcode == Some(0x4a)).map_err(fail_msg)?;
        let ed = decode_speak(&echo.body).map_err(|e| fail_msg(format!("{e}")))?;
        let gd = decode_speak(&got.body).map_err(|e| fail_msg(format!("{e}")))?;
        if ed.speaker != "->HeadlessChTwo" || gd.speaker != "HeadlessChOne" || gd.text != "secret-hi" {
            return Err(fail_ev("whisper mismatch", format!("echo={ed:?}, got={gd:?}")));
        }
        c.pump(Duration::from_millis(120));
        if c.packets_from(sc).any(|p| p.opcode == Some(0x4a)) {
            return Err(fail_msg("whisper leaked to third player"));
        }
        let s = a.next_seq();
        a.say("ghost", 2, Some("NoSuchWhisper99")).map_err(fail_msg)?;
        let _ = a.wait_packet(s, timeout, |p| p.opcode == Some(0x25)).map_err(fail_msg)?;

        // 4. Party (3): solo rejected; party member receives; outsider does not.
        let sc = c.next_seq();
        c.say("no-party", 3, None).map_err(fail_msg)?;
        let _ = c.wait_packet(sc, timeout, |p| p.opcode == Some(0x25)).map_err(fail_msg)?;
        let sb = b.next_seq();
        a.ask_for_team_up("HeadlessChTwo", 0).map_err(fail_msg)?;
        let _ = b.wait_packet(sb, timeout, |p| p.opcode == Some(0x39)).map_err(fail_msg)?;
        b.answer_for_team_up(1).map_err(fail_msg)?;
        a.pump(Duration::from_millis(200));
        let sa = a.next_seq();
        let sb = b.next_seq();
        let sc = c.next_seq();
        a.say("party-hi", 3, None).map_err(fail_msg)?;
        let _ = a.wait_packet(sa, timeout, |p| p.opcode == Some(0x4a) && decode_speak(&p.body).is_ok_and(|s| s.kind == 3 && s.text == "party-hi")).map_err(fail_msg)?;
        let _ = b.wait_packet(sb, timeout, |p| p.opcode == Some(0x4a) && decode_speak(&p.body).is_ok_and(|s| s.kind == 3 && s.text == "party-hi")).map_err(fail_msg)?;
        c.pump(Duration::from_millis(120));
        if c.packets_from(sc).any(|p| p.opcode == Some(0x4a) && decode_speak(&p.body).is_ok_and(|s| s.text == "party-hi")) {
            return Err(fail_msg("party chat leaked to outsider"));
        }
        a.request_dismiss_party().map_err(fail_msg)?;
        a.pump(Duration::from_millis(120));

        // 5. Clan (4): clanless rejected; Ally (9), CC (15), Hero (17) negative guards
        // run in a fresh flood window followed immediately by a positive CHAT_ALL control
        // (4 negative + 1 positive = 5 <= 6) so the flood guard cannot mask missing channel guards.
        std::thread::sleep(Duration::from_millis(2100));
        let sa_neg = a.next_seq();
        let sb_neg = b.next_seq();
        let sc_neg = c.next_seq();
        for ch in [4, 9, 15, 17] {
            let s = a.next_seq();
            a.say("neg-guard", ch, None).map_err(fail_msg)?;
            let _ = a
                .wait_packet(s, timeout, |p| p.opcode == Some(0x25))
                .map_err(|e| fail_ev(format!("chat kind {ch} negative guard missing ActionFailed"), e))?;
        }
        a.pump(Duration::from_millis(120));
        b.pump(Duration::from_millis(120));
        c.pump(Duration::from_millis(120));
        if a.packets_from(sa_neg).any(|p| p.opcode == Some(0x4a))
            || b.packets_from(sb_neg).any(|p| p.opcode == Some(0x4a))
            || c.packets_from(sc_neg).any(|p| p.opcode == Some(0x4a))
        {
            return Err(fail_msg("negative chat guard leaked a 0x4a broadcast"));
        }
        let sa_ctrl = a.next_seq();
        let sb_ctrl = b.next_seq();
        a.say("neg-guard-ctrl", 0, None).map_err(fail_msg)?;
        let _ = a
            .wait_packet(sa_ctrl, timeout, |p| {
                p.opcode == Some(0x4a)
                    && decode_speak(&p.body).is_ok_and(|s| s.kind == 0 && s.text == "neg-guard-ctrl")
            })
            .map_err(|e| fail_ev("positive CHAT_ALL control blocked after negative guards (flood guard masked them?)", e))?;
        let _ = b
            .wait_packet(sb_ctrl, timeout, |p| {
                p.opcode == Some(0x4a)
                    && decode_speak(&p.body).is_ok_and(|s| s.kind == 0 && s.text == "neg-guard-ctrl")
            })
            .map_err(|e| fail_ev("positive CHAT_ALL control missing on near client", e))?;
        admin_set_level(&mut a, 20, timeout).map_err(fail_msg)?;
        admin_give_adena(&mut a, "HeadlessChOne", 1_000_000, timeout).map_err(fail_msg)?;
        talk_to_npc_at(&mut a, 7026, (-83_326, 242_964, -3_718), timeout).map_err(fail_msg)?;
        a.bypass("clan create ParityD9Clan").map_err(fail_msg)?;
        a.pump(Duration::from_millis(350));
        admin_teleport_and_appear(&mut b, -83_296, 242_964, -3_718, timeout).map_err(fail_msg)?;
        let sb = b.next_seq();
        a.request_join_pledge(ui_b.actor_id).map_err(fail_msg)?;
        let _ = b.wait_packet(sb, timeout, |p| p.opcode == Some(0x32)).map_err(fail_msg)?;
        b.request_answer_join_pledge(1).map_err(fail_msg)?;
        a.pump(Duration::from_millis(300));
        let sa = a.next_seq();
        let sb = b.next_seq();
        let sc = c.next_seq();
        std::thread::sleep(Duration::from_millis(2100));
        a.say("clan-hi", 4, None).map_err(fail_msg)?;
        let _ = a.wait_packet(sa, timeout, |p| p.opcode == Some(0x4a) && decode_speak(&p.body).is_ok_and(|s| s.kind == 4 && s.text == "clan-hi")).map_err(fail_msg)?;
        let _ = b.wait_packet(sb, timeout, |p| p.opcode == Some(0x4a) && decode_speak(&p.body).is_ok_and(|s| s.kind == 4 && s.text == "clan-hi")).map_err(fail_msg)?;
        c.pump(Duration::from_millis(120));
        if c.packets_from(sc).any(|p| p.opcode == Some(0x4a) && decode_speak(&p.body).is_ok_and(|s| s.text == "clan-hi")) {
            return Err(fail_msg("clan chat leaked to outsider"));
        }

        // 6. Flood guard: after clean 2s window, 6 rapid messages succeed and 7th is rejected.
        std::thread::sleep(Duration::from_millis(2100));
        for i in 0..6 {
            let s = c.next_seq();
            c.say(&format!("flood-{i}"), 0, None).map_err(fail_msg)?;
            let _ = c
                .wait_packet(s, timeout, |p| p.opcode == Some(0x4a))
                .map_err(|e| fail_ev(format!("flood msg {i} unexpectedly rejected"), e))?;
        }
        let s = c.next_seq();
        c.say("flood-burst", 0, None).map_err(fail_msg)?;
        let _ = c
            .wait_packet(s, timeout, |p| p.opcode == Some(0x25))
            .map_err(|e| fail_ev("7th rapid chat message was not throttled by flood guard", e))?;
        let _ = ui_a;
        Ok("All/Shout/Trade/Whisper/Party/Clan delivery + range scoping + Ally/CC/Hero negative guards + flood guard verified".to_string())
    })();
    a.logout_graceful(Duration::from_secs(2));
    b.logout_graceful(Duration::from_secs(2));
    c.logout_graceful(Duration::from_secs(2));
    res
}
