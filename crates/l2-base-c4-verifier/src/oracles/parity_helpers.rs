//! Shared clean-room helpers for the 4 C4 behavioral parity oracle modules.
//!
//! Strictly enforces judge/executor separation:
//! - Fresh isolated `--no-default-features` (0-bot) `ServerHarness` instances
//! - ZERO SQL `INSERT`/`UPDATE`/`DELETE` writes (read-only via `open_db_readonly`)
//! - Bounds-checked decoders and explicit error propagation (zero panics)

use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::oracles::{
    open_db_readonly, oracle_base_ini_content, oracle_env, oracle_env_with_geodata, OracleConfig,
    OracleCtx,
};
use crate::server_harness::{HarnessOptions, ServerHarness};
use crate::smokes::{dist_2d, select_target, wait_for_mob};
use crate::wire_client::{
    decode_items_list, decode_npc_html_message, decode_purchase_list, decode_status_update,
    decode_teleport_to_location, decode_user_info, C4WireClient, ItemListEntry, UserInfoPacket,
};

pub(crate) const TRACKING_ISSUE: &str = "TON14/L2Solo#492";
pub(crate) const ATTR_CUR_HP: i32 = 9;
pub(crate) const ATTR_MAX_HP: i32 = 10;
pub(crate) const ATTR_CUR_MP: i32 = 11;
pub(crate) const ATTR_MAX_MP: i32 = 12;

/// Verdict payload for a single parity check: `Ok(pass_msg)` or `Err((fail_msg, evidence))`.
pub(crate) type CheckOutcome = Result<String, (String, Option<String>)>;

/// Records one structured oracle check verdict via `match` (never an unconditional `ctx.fail`).
pub(crate) fn record_check(ctx: &mut OracleCtx, id: &str, group: &str, outcome: CheckOutcome) {
    match outcome {
        Ok(msg) => ctx.pass(id, group, msg),
        Err((msg, evidence)) => ctx.fail(id, group, Some(TRACKING_ISSUE), None, msg, evidence),
    }
}

/// Converts a plain `String` error into a structured `CheckOutcome` failure.
pub(crate) fn fail_msg(msg: impl Into<String>) -> (String, Option<String>) {
    (msg.into(), None)
}

/// Converts a `String` error + evidence string into a structured `CheckOutcome` failure.
pub(crate) fn fail_ev(msg: impl Into<String>, ev: impl Into<String>) -> (String, Option<String>) {
    (msg.into(), Some(ev.into()))
}

/// Spawns an isolated 0-bot `ServerHarness` for one parity oracle module.
pub(crate) fn spawn_parity_harness(
    config: &OracleConfig,
    temp_prefix: &'static str,
    use_geodata: bool,
) -> Result<(ServerHarness, u16), String> {
    let env = if use_geodata {
        oracle_env_with_geodata(&config.data_dir)
    } else {
        oracle_env()
    };
    let opts = HarnessOptions {
        data_dir: Some(config.data_dir.clone()),
        ini_content: Some(oracle_base_ini_content().to_string()),
        temp_prefix,
        ..HarnessOptions::default()
    };
    let harness = ServerHarness::spawn_custom(
        &config.repo_root,
        &config.binary_path,
        opts,
        Duration::from_secs(45),
        &env,
    )?;
    let port = harness.game_port();
    Ok((harness, port))
}

/// Logs in an account, creates `char_name` if missing, enters world, and waits for initial packets.
pub(crate) fn login_or_create_char(
    game_port: u16,
    account: &str,
    char_name: &str,
    class_id: i32,
    timeout: Duration,
) -> Result<(C4WireClient, UserInfoPacket), String> {
    let (mut client, info) =
        C4WireClient::connect_direct_zero_auth("127.0.0.1", game_port, account, timeout)?;
    let slot = if let Some(pos) = info.chars.iter().position(|c| c.name == char_name) {
        i32::try_from(pos).map_err(|_| format!("char slot overflow: {pos}"))?
    } else {
        let updated = client.create_char(char_name, 0, 0, class_id, 0, 0, 0, timeout)?;
        let pos = updated
            .chars
            .iter()
            .position(|c| c.name == char_name)
            .ok_or_else(|| format!("created char '{char_name}' missing from lobby"))?;
        i32::try_from(pos).map_err(|_| format!("char slot overflow: {pos}"))?
    };
    let ui = client.enter_world(slot, timeout)?;
    client.pump(Duration::from_millis(250));
    Ok((client, ui))
}

/// Sends `.admin` chat command and waits for the `NpcHtmlMessage (0x0f)` response.
pub(crate) fn open_admin_panel(client: &mut C4WireClient, timeout: Duration) -> Result<(), String> {
    let seq = client.next_seq();
    client.say(".admin", 0, None)?;
    client
        .wait_packet(seq, timeout, |p| p.opcode == Some(0x0f))
        .map_err(|e| format!("open .admin panel failed: {e}"))?;
    Ok(())
}

/// Sets a player's level via the `.admin` panel and waits for the updated `UserInfo (0x04)`.
pub(crate) fn admin_set_level(
    client: &mut C4WireClient,
    level: i32,
    timeout: Duration,
) -> Result<UserInfoPacket, String> {
    open_admin_panel(client, timeout)?;
    let seq = client.next_seq();
    client.bypass(&format!("admin-set-level {level}"))?;
    let pkt = client
        .wait_packet(seq, timeout, |p| p.opcode == Some(0x04))
        .map_err(|e| format!("admin-set-level {level} wait UserInfo: {e}"))?;
    let ui = decode_user_info(&pkt.body).map_err(|e| format!("decode UserInfo: {e}"))?;
    client.pump(Duration::from_millis(120));
    Ok(ui)
}

/// Changes class via the `.admin` panel (`change-class <class_id>`).
pub(crate) fn admin_change_class(
    client: &mut C4WireClient,
    class_id: i32,
    timeout: Duration,
) -> Result<UserInfoPacket, String> {
    open_admin_panel(client, timeout)?;
    let seq = client.next_seq();
    client.bypass(&format!("change-class {class_id}"))?;
    let pkt = client
        .wait_packet(seq, timeout, |p| p.opcode == Some(0x04))
        .map_err(|e| format!("change-class {class_id} wait UserInfo: {e}"))?;
    let ui = decode_user_info(&pkt.body).map_err(|e| format!("decode UserInfo: {e}"))?;
    client.pump(Duration::from_millis(120));
    Ok(ui)
}

/// Grants adena via `.admin` panel and waits for `ItemsList (0x1b)`.
pub(crate) fn admin_give_adena(
    client: &mut C4WireClient,
    target_name: &str,
    amount: i64,
    timeout: Duration,
) -> Result<(), String> {
    open_admin_panel(client, timeout)?;
    let seq = client.next_seq();
    client.bypass(&format!("admin-give-adena {target_name} {amount}"))?;
    client
        .wait_packet(seq, timeout, |p| p.opcode == Some(0x1b))
        .map_err(|e| format!("admin-give-adena {target_name} {amount}: {e}"))?;
    Ok(())
}

/// Applies the full `.admin` buff bundle to the character.
pub(crate) fn admin_full_buff(client: &mut C4WireClient, timeout: Duration) -> Result<(), String> {
    open_admin_panel(client, timeout)?;
    let seq = client.next_seq();
    client.bypass("admin-full-buff")?;
    client
        .wait_packet(seq, timeout, |p| p.opcode == Some(0x7f) || p.opcode == Some(0x04))
        .map_err(|e| format!("admin-full-buff wait packet: {e}"))?;
    client.pump(Duration::from_millis(150));
    Ok(())
}

/// Teleports via `.admin` panel and verifies `TeleportToLocation (0x28)` arrives near destination.
pub(crate) fn admin_teleport_and_appear(
    client: &mut C4WireClient,
    x: i32,
    y: i32,
    z: i32,
    timeout: Duration,
) -> Result<u64, String> {
    let actor_id = client
        .actor_id()
        .ok_or_else(|| "missing actor_id before teleport".to_string())?;
    open_admin_panel(client, timeout)?;
    let seq = client.next_seq();
    client.bypass(&format!("admin-teleport {x} {y} {z}"))?;
    let tp_pkt = client
        .wait_packet(seq, timeout, |p| {
            p.opcode == Some(0x28)
                && decode_teleport_to_location(&p.body).is_ok_and(|tp| tp.target_id == actor_id)
        })
        .map_err(|e| format!("admin-teleport ({x},{y},{z}) wait 0x28: {e}"))?;
    let tp = decode_teleport_to_location(&tp_pkt.body)
        .map_err(|e| format!("decode TeleportToLocation: {e}"))?;
    if dist_2d(tp.x, tp.y, x, y) > 100.0 {
        return Err(format!(
            "teleport mismatch: got ({},{},{}), expected ({x},{y},{z})",
            tp.x, tp.y, tp.z
        ));
    }
    client.pump(Duration::from_millis(350));
    Ok(tp_pkt.seq.saturating_add(1))
}

/// Sends exact-length `Purchase (0x1f)` frame (`9 + 1*8 = 17` bytes).
pub(crate) fn send_purchase_raw(
    client: &mut C4WireClient,
    list_id: i32,
    self_id: i32,
    amount: i32,
) -> Result<(), String> {
    let mut buy = Vec::with_capacity(17);
    buy.push(0x1f);
    buy.extend_from_slice(&list_id.to_le_bytes());
    buy.extend_from_slice(&1i32.to_le_bytes());
    buy.extend_from_slice(&self_id.to_le_bytes());
    buy.extend_from_slice(&amount.to_le_bytes());
    client.send_raw(&buy)
}

/// Buys `amount` of `self_id` from `.admin` shop category `category`.
pub(crate) fn admin_shop_buy(
    client: &mut C4WireClient,
    category: &str,
    self_id: i32,
    amount: i32,
    timeout: Duration,
) -> Result<Vec<ItemListEntry>, String> {
    open_admin_panel(client, timeout)?;
    let seq_list = client.next_seq();
    client.bypass(&format!("admin-shop {category}"))?;
    let pkt = client
        .wait_packet(seq_list, timeout, |p| p.opcode == Some(0x11))
        .map_err(|e| format!("admin-shop '{category}' wait PurchaseList: {e}"))?;
    let pl = decode_purchase_list(&pkt.body).map_err(|e| format!("decode PurchaseList: {e}"))?;
    if !pl.entries.iter().any(|(id, _)| *id == self_id) {
        return Err(format!(
            "admin-shop '{category}' does not contain item {self_id} (count={})",
            pl.entries.len()
        ));
    }
    let seq_buy = client.next_seq();
    send_purchase_raw(client, pl.list_id, self_id, amount)?;
    let inv_pkt = client
        .wait_packet(seq_buy, timeout, |p| p.opcode == Some(0x1b))
        .map_err(|e| format!("admin-shop buy item {self_id} wait ItemsList: {e}"))?;
    let inv = decode_items_list(&inv_pkt.body).map_err(|e| format!("decode ItemsList: {e}"))?;
    Ok(inv.items)
}

/// Teleports near `(x, y, z)`, finds an NPC matching `template_id`, selects it, and opens dialog.
pub(crate) fn talk_to_npc_at(
    client: &mut C4WireClient,
    template_id: i32,
    spot: (i32, i32, i32),
    timeout: Duration,
) -> Result<(i32, String), String> {
    let _since_tp = admin_teleport_and_appear(client, spot.0, spot.1, spot.2, timeout)?;
    let empty = HashSet::new();
    let npc = wait_for_mob(client, template_id, false, &empty, 2500.0, timeout)
        .map_err(|e| format!("wait for NPC {template_id} at {spot:?}: {e}"))?;
    select_target(client, npc.object_id, npc.x, npc.y, npc.z, timeout)
        .map_err(|e| format!("select NPC {template_id}: {e}"))?;
    let seq = client.next_seq();
    client.action(npc.object_id, npc.x, npc.y, npc.z, false)?;
    let html_pkt = client
        .wait_packet(seq, timeout, |p| p.opcode == Some(0x0f))
        .map_err(|e| format!("talk NPC {template_id} wait NpcHtmlMessage: {e}"))?;
    let html = decode_npc_html_message(&html_pkt.body)
        .map_err(|e| format!("decode NpcHtmlMessage: {e}"))?;
    Ok((npc.object_id, html.html))
}

/// Reads the latest `(cur_hp, cur_mp)` from `StatusUpdate (0x0e)` packets since `since_seq`.
pub(crate) fn latest_hp_mp_for(
    client: &C4WireClient,
    actor_id: i32,
    since_seq: u64,
) -> (Option<u32>, Option<u32>) {
    let mut hp = None;
    let mut mp = None;
    for pkt in client.packets_from(since_seq) {
        if pkt.opcode == Some(0x0e)
            && let Ok(su) = decode_status_update(&pkt.body)
            && su.object_id == actor_id
        {
            for (attr, val) in su.attrs {
                if attr == ATTR_CUR_HP {
                    hp = Some(val);
                } else if attr == ATTR_CUR_MP {
                    mp = Some(val);
                }
            }
        }
    }
    (hp, mp)
}

/// Waits up to `wait` for a `StatusUpdate (0x0e)` carrying `attr_id` for `actor_id`.
pub(crate) fn wait_status_attr(
    client: &mut C4WireClient,
    actor_id: i32,
    attr_id: i32,
    since_seq: u64,
    wait: Duration,
) -> Option<u32> {
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        if let Some(val) = client
            .packet_log()
            .iter()
            .rev()
            .take_while(|p| p.seq >= since_seq)
            .find_map(|p| {
                if p.opcode == Some(0x0e)
                    && let Ok(su) = decode_status_update(&p.body)
                    && su.object_id == actor_id
                {
                    return su
                        .attrs
                        .into_iter()
                        .find(|(a, _)| *a == attr_id)
                        .map(|(_, v)| v);
                }
                None
            })
        {
            return Some(val);
        }
        let _ = client.poll_packet(Duration::from_millis(80));
    }
    None
}

// --- Strictly read-only SQLite helpers (`OpenFlags::SQLITE_OPEN_READ_ONLY`) ---

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CharRoRow {
    pub id: i64,
    pub level: i64,
    pub exp: i64,
    pub sp: i64,
    pub pvp: i64,
    pub pk: i64,
    pub karma: i64,
    pub clan_id: i64,
    pub clan_join_expiry: i64,
    pub clan_create_expiry: i64,
}

pub(crate) fn read_char_ro(db_path: &Path, char_name: &str) -> Result<CharRoRow, String> {
    let conn = open_db_readonly(db_path)?;
    conn.query_row(
        "SELECT id, level, exp, sp, pvp, pk, karma, clanId, clanJoinExpiryTime, clanCreateExpiryTime \
         FROM characters WHERE name = ?1",
        rusqlite::params![char_name],
        |r| {
            Ok(CharRoRow {
                id: r.get(0)?,
                level: r.get(1)?,
                exp: r.get(2)?,
                sp: r.get(3)?,
                pvp: r.get(4)?,
                pk: r.get(5)?,
                karma: r.get(6)?,
                clan_id: r.get(7)?,
                clan_join_expiry: r.get(8)?,
                clan_create_expiry: r.get(9)?,
            })
        },
    )
    .map_err(|e| format!("read-only character query '{char_name}': {e}"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClanRoRow {
    pub id: i64,
    pub level: i64,
    pub ally_id: i64,
    pub dissolving_expiry: i64,
    pub char_penalty_expiry: i64,
    pub ally_dissolve_at: i64,
    pub ally_oust_at: i64,
}

pub(crate) fn read_clan_ro(db_path: &Path, clan_name: &str) -> Result<Option<ClanRoRow>, String> {
    let conn = open_db_readonly(db_path)?;
    let res = conn.query_row(
        "SELECT id, level, allyId, dissolvingExpiryTime, charPenaltyExpiryTime, allyDissolveAt, allyOustAt \
         FROM clans WHERE name = ?1",
        rusqlite::params![clan_name],
        |r| {
            Ok(ClanRoRow {
                id: r.get(0)?,
                level: r.get(1)?,
                ally_id: r.get(2)?,
                dissolving_expiry: r.get(3)?,
                char_penalty_expiry: r.get(4)?,
                ally_dissolve_at: r.get(5)?,
                ally_oust_at: r.get(6)?,
            })
        },
    );
    match res {
        Ok(row) => Ok(Some(row)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(format!("read-only clan query '{clan_name}': {e}")),
    }
}

pub(crate) fn read_item_total_ro(
    db_path: &Path,
    char_name: &str,
    self_id: i32,
) -> Result<i64, String> {
    let conn = open_db_readonly(db_path)?;
    let total: Option<i64> = conn
        .query_row(
            "SELECT SUM(i.amount) FROM items i \
             JOIN characters c ON c.id = i.characterId \
             WHERE c.name = ?1 AND i.selfId = ?2",
            rusqlite::params![char_name, self_id],
            |r| r.get(0),
        )
        .map_err(|e| format!("read-only item sum '{char_name}' item {self_id}: {e}"))?;
    Ok(total.unwrap_or(0))
}

pub(crate) fn read_item_latest_ro(
    db_path: &Path,
    char_name: &str,
    self_id: i32,
) -> Result<Option<(i32, i64, i32)>, String> {
    let conn = open_db_readonly(db_path)?;
    let res = conn.query_row(
        "SELECT i.id, i.amount, i.enchant FROM items i \
         JOIN characters c ON c.id = i.characterId \
         WHERE c.name = ?1 AND i.selfId = ?2 \
         ORDER BY i.id DESC LIMIT 1",
        rusqlite::params![char_name, self_id],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
    );
    match res {
        Ok((id, amt, enc)) => {
            let oid = i32::try_from(id).map_err(|_| format!("item id overflow: {id}"))?;
            let ench = i32::try_from(enc).map_err(|_| format!("enchant overflow: {enc}"))?;
            Ok(Some((oid, amt, ench)))
        }
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(format!("read-only item latest '{char_name}' item {self_id}: {e}")),
    }
}

pub(crate) fn count_table_rows_ro(db_path: &Path, table: &str) -> Result<i64, String> {
    let sql = match table {
        "castle_sieges" => "SELECT COUNT(*) FROM castle_sieges",
        "clan_halls" => "SELECT COUNT(*) FROM clan_halls",
        "clan_hall_bids" => "SELECT COUNT(*) FROM clan_hall_bids",
        "clan_warehouse_items" => "SELECT COUNT(*) FROM clan_warehouse_items",
        "olympiad_nobles" => "SELECT COUNT(*) FROM olympiad_nobles",
        "olympiad_fights" => "SELECT COUNT(*) FROM olympiad_fights",
        "raid_boss_state" => "SELECT COUNT(*) FROM raid_boss_state",
        other => return Err(format!("disallowed table name for read-only count: {other}")),
    };
    let conn = open_db_readonly(db_path)?;
    conn.query_row(sql, [], |r| r.get(0))
        .map_err(|e| format!("read-only count {table}: {e}"))
}

/// Checks if a freshly bootstrapped server can be stopped cleanly and logs the tail on error.
pub(crate) fn finalize_harness(ctx: &mut OracleCtx, mut harness: ServerHarness) {
    let status = harness.stop_keep_db();
    if !status.clean {
        ctx.server_log_tail = Some(status.log_full);
    }
}
