#![forbid(unsafe_code)]
#![cfg(feature = "bots")]
//! Slice L2-0: Unseeded Layer 2 living-world persistence, reboot hydration, and
//! clan-hall auction settlement oracle.
//!
//! Runs against freshly bootstrapped isolated temp SQLite databases and ephemeral
//! ports with **zero SQL writes** (`INSERT`/`UPDATE`/`DELETE` forbidden — SQLite
//! is opened strictly `SQLITE_OPEN_READ_ONLY`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use l2_server::auth_server::SessionAdmissionBook;
use l2_server::config::ServerConfig;
use l2_server::data_loader::LoadedWorldData;
use l2_server::game_server::{GameServer, GameServerOptions, SimulationConfig};
use l2_server::persistence::WorldStore;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

const GAME_PROTOCOL: i32 = 656;
const ADENA_ITEM_ID: i64 = 57;
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const READY_TIMEOUT: Duration = Duration::from_secs(60);
const STOP_TIMEOUT: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_secs(2);
const PERSIST_GRACE: Duration = Duration::from_secs(10);
const REBOOT_SETTLE: Duration = Duration::from_secs(5);
const CH_BID_WAIT_AFTER_LV2: Duration = Duration::from_secs(60);
const CH_REBOOT_SETTLE: Duration = Duration::from_secs(2);

#[cfg(not(debug_assertions))]
const PHASE1_MILESTONE_TIMEOUT: Duration = Duration::from_secs(240);
#[cfg(debug_assertions)]
const PHASE1_MILESTONE_TIMEOUT: Duration = Duration::from_secs(360);

const FAST_PROGRESS_INI: &str = r#"
[General]
maxLevel = 78
progressionPreset = x50
expRate = 2.0
spRate = 2.0
adenaRate = 1.0
dropChanceRate = 0.3

[BotPopulation]
enabled = true
backgroundResolverEnabled = true
maxPlayingPopulation = 750
maxBots = 750
starterBotsPerRace = 25
classMix = humanFighter:6,humanMystic:5,elfFighter:4,elfMystic:3,darkFighter:4,darkMystic:3,orcFighter:2,orcMystic:2,dwarf:2
opportunisticRaidsEnabled = true

[ClanSimulation]
enabled = true
maxBotClans = 15
maxBotMemberShare = 0.70
founderMinLevel = 20
founderQuorum = 5
resolveIntervalMs = 5000

[ClanWars]
enabled = true

[Sieges]
enabled = true
botSieges = true
intervalDays = 0.125
registrationLeadMinutes = 15
durationMinutes = 60

[WorldObserver]
enabled = true
"#;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "l2_layer2_e2e_{tag}_{}_{}_{nanos}",
            std::process::id(),
            seq
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("resolve repo root")
        .to_path_buf()
}

struct ServerGuard {
    child: Option<Child>,
    observer_port: u16,
    stderr_path: PathBuf,
}

impl ServerGuard {
    fn spawn(
        tag: &str,
        dir: &TempDirGuard,
        db_path: &Path,
        ini_body: &str,
        world_time_scale: &str,
    ) -> Self {
        let root = repo_root();
        let data_dir = root.join("data");
        let default_ini = root.join("config").join("default.ini");
        let override_ini = dir.path.join(format!("{tag}.ini"));
        let ready_file = dir.path.join(format!("{tag}.ready.json"));
        let stderr_path = dir.path.join(format!("{tag}.stderr.log"));
        let _ = fs::remove_file(&ready_file);
        fs::write(&override_ini, ini_body).expect("write override ini");
        let stderr_file = fs::File::create(&stderr_path).expect("create stderr log");

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_l2-server"));
        cmd.env_remove("L2NODE_SHARED_CONFIG_FILE")
            .env("L2NODE_CONFIG_FILE", &override_ini)
            .env("L2NODE_WORLD_TIME_SCALE", world_time_scale)
            .arg("--config")
            .arg(&default_ini)
            .arg("--data-dir")
            .arg(&data_dir)
            .arg("--db-path")
            .arg(db_path)
            .arg("--bind")
            .arg("127.0.0.1")
            .arg("--auth-port")
            .arg("0")
            .arg("--game-port")
            .arg("0")
            .arg("--observer-port")
            .arg("0")
            .arg("--advertised-ip")
            .arg("127.0.0.1")
            .arg("--allow-direct-zero-auth")
            .arg("--ready-file")
            .arg(&ready_file)
            .arg("--exit-on-stdin-eof")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file));

        let mut child = cmd.spawn().expect("spawn l2-server");
        let deadline = Instant::now() + READY_TIMEOUT;
        let observer_port = loop {
            if let Ok(raw) = fs::read_to_string(&ready_file)
                && let Ok(v) = serde_json::from_str::<Value>(&raw)
            {
                let gp = v.get("gamePort").and_then(Value::as_u64).unwrap_or(0) as u16;
                let op = v.get("observerPort").and_then(Value::as_u64).unwrap_or(0) as u16;
                if gp > 0 && op > 0 {
                    break op;
                }
            }
            if let Some(status) = child.try_wait().expect("poll child") {
                let err = fs::read_to_string(&stderr_path).unwrap_or_default();
                panic!("l2-server ({tag}) exited early ({status}): {err}");
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for ready file ({tag})"
            );
            std::thread::sleep(Duration::from_millis(50));
        };

        Self {
            child: Some(child),
            observer_port,
            stderr_path,
        }
    }

    fn stop_clean(&mut self) -> (Option<i32>, bool, String) {
        let mut exit_code = None;
        let mut timed_out = false;
        if let Some(mut child) = self.child.take() {
            drop(child.stdin.take());
            let deadline = Instant::now() + STOP_TIMEOUT;
            loop {
                match child.try_wait().expect("poll child shutdown") {
                    Some(status) => {
                        exit_code = status.code();
                        break;
                    }
                    None if Instant::now() >= deadline => {
                        timed_out = true;
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    None => std::thread::sleep(Duration::from_millis(50)),
                }
            }
        }
        let stderr = fs::read_to_string(&self.stderr_path).unwrap_or_default();
        (exit_code, timed_out, stderr)
    }
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.stop_clean();
    }
}

fn check_stderr_hygiene(label: &str, exit_code: Option<i32>, timed_out: bool, stderr: &str, failures: &mut Vec<String>) {
    if timed_out {
        failures.push(format!("{label}: server did not exit cleanly within {STOP_TIMEOUT:?} after stdin EOF"));
    } else if exit_code != Some(0) {
        failures.push(format!("{label}: server exited with non-zero status {exit_code:?}"));
    }
    let bad_lines: Vec<&str> = stderr
        .lines()
        .filter(|line| {
            line.contains("ERROR")
                || line.contains("panicked at")
                || line.contains("panic:")
                || line.contains("SQLITE_BUSY")
        })
        .collect();
    if !bad_lines.is_empty() {
        failures.push(format!(
            "{label}: stderr contains {} error/panic/SQLITE_BUSY line(s): {}",
            bad_lines.len(),
            bad_lines.into_iter().take(5).collect::<Vec<_>>().join(" | ")
        ));
    }
}

fn open_db_ro(db_path: &Path) -> Connection {
    Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .expect("open SQLite read-only")
}

fn http_get_json_opt(port: u16, path: &str) -> Option<Value> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(IO_TIMEOUT)).ok()?;
    stream.set_write_timeout(Some(IO_TIMEOUT)).ok()?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).ok()?;
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).ok()?;
    let split = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
    serde_json::from_slice(&buf[split + 4..]).ok()
}

fn http_get_json(port: u16, path: &str) -> Value {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect observer");
    stream.set_read_timeout(Some(IO_TIMEOUT)).expect("set read timeout");
    stream.set_write_timeout(Some(IO_TIMEOUT)).expect("set write timeout");
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).expect("write HTTP GET");
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).expect("read HTTP response");
    let split = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP header separator");
    let body = &buf[split + 4..];
    serde_json::from_slice(body).unwrap_or_else(|e| {
        panic!("invalid JSON from {path}: {e}; body={}", String::from_utf8_lossy(body))
    })
}

#[derive(Debug, Default)]
struct LiveSummary {
    generated_at_ms: i64,
    total_bots: u64,
    clans_total: usize,
    clans_lv2_plus: usize,
    war_declarations: usize,
    war_clans_nonempty: usize,
    castle_owners: BTreeMap<i64, i64>,
    respawning_rbs: u64,
    native_runtime: bool,
}

fn json_u64(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_f64().filter(|n| n.is_finite() && *n >= 0.0).map(|n| n as u64))
}

fn fetch_live_summary(observer_port: u16) -> Option<LiveSummary> {
    let status = http_get_json_opt(observer_port, "/observer/api/world/status")?;
    let clans = http_get_json_opt(observer_port, "/observer/api/clans")?;
    let wars = http_get_json_opt(observer_port, "/observer/api/clans/wars")?;
    let sieges = http_get_json_opt(observer_port, "/observer/api/sieges")?;

    let generated_at_ms = status
        .get("generatedAt")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let total_bots = status
        .pointer("/population/total")
        .and_then(json_u64)
        .or_else(|| status.pointer("/runtime/bots").and_then(json_u64))
        .unwrap_or(0);
    let native_runtime = status
        .pointer("/runtime/native")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let respawning_rbs = status
        .pointer("/raidBosses/counts/respawning")
        .and_then(json_u64)
        .unwrap_or(0);

    let clan_arr = clans.get("clans").and_then(Value::as_array);
    let clans_total = clan_arr.map_or(0, Vec::len);
    let clans_lv2_plus = clan_arr.map_or(0, |arr| {
        arr.iter()
            .filter(|c| c.get("level").and_then(Value::as_i64).unwrap_or(0) >= 2)
            .count()
    });
    let war_clans_nonempty = clan_arr.map_or(0, |arr| {
        arr.iter()
            .filter(|c| {
                c.get("atWarWith")
                    .and_then(Value::as_array)
                    .is_some_and(|w| !w.is_empty())
            })
            .count()
    });
    let war_declarations = wars
        .get("declarations")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);

    let mut castle_owners = BTreeMap::new();
    if let Some(arr) = sieges.get("castles").and_then(Value::as_array) {
        for castle in arr {
            let Some(cid) = castle.get("id").and_then(Value::as_i64) else {
                continue;
            };
            if let Some(owner_id) = castle
                .pointer("/owner/id")
                .and_then(Value::as_i64)
                .filter(|&id| id > 0)
            {
                castle_owners.insert(cid, owner_id);
            }
        }
    }

    Some(LiveSummary {
        generated_at_ms,
        total_bots,
        clans_total,
        clans_lv2_plus,
        war_declarations,
        war_clans_nonempty,
        castle_owners,
        respawning_rbs,
        native_runtime,
    })
}

#[derive(Debug, Default)]
struct DbSnapshot {
    bot_count: i64,
    clan_count: i64,
    clan_lv2_plus_count: i64,
    castle_rows: i64,
    castle_owners: BTreeMap<i64, i64>,
    castle_sample: String,
    clan_war_pairs: BTreeSet<(i64, i64)>,
    raid_boss_respawns: BTreeMap<i64, i64>,
    cwh_bot_rows: i64,
    cwh_bot_adena: i64,
    cwh_bot_duplicate_adena_stacks: i64,
    clan_halls_open: i64,
    clan_halls_owned_by_bot: i64,
    clan_hall_auction_end_range: Option<(i64, i64)>,
    ch_bot_bids: BTreeSet<(i64, i64)>,
    ch_bot_bid_rows: i64,
    bot_enchanted_items: i64,
    bot_pvp_chars: i64,
}

fn read_db_snapshot(db_path: &Path) -> DbSnapshot {
    let conn = open_db_ro(db_path);
    let mut snap = DbSnapshot::default();

    snap.bot_count = conn
        .query_row(
            "SELECT COUNT(*) FROM characters WHERE username LIKE 'bot\\_%' ESCAPE '\\'",
            [],
            |r| r.get(0),
        )
        .expect("query bot_count");
    snap.clan_count = conn
        .query_row("SELECT COUNT(*) FROM clans", [], |r| r.get(0))
        .expect("query clan_count");
    snap.clan_lv2_plus_count = conn
        .query_row("SELECT COUNT(*) FROM clans WHERE level >= 2", [], |r| r.get(0))
        .expect("query clan_lv2_plus_count");

    {
        let mut stmt = conn
            .prepare("SELECT castleId, state FROM castle_sieges ORDER BY castleId")
            .expect("prepare castle_sieges");
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
            .expect("query castle_sieges");
        for row in rows {
            let (castle_id, raw) = row.expect("castle_sieges row");
            snap.castle_rows += 1;
            if snap.castle_sample.is_empty() {
                snap.castle_sample = format!("castle {castle_id}: {raw}");
            }
            if let Ok(json) = serde_json::from_str::<Value>(&raw)
                && let Some(owner_id) = json
                    .get("ownerClanId")
                    .and_then(Value::as_i64)
                    .filter(|&id| id > 0)
            {
                snap.castle_owners.insert(castle_id, owner_id);
            }
        }
    }

    {
        let mut stmt = conn
            .prepare("SELECT attackerClanId, defenderClanId FROM clan_wars ORDER BY attackerClanId, defenderClanId")
            .expect("prepare clan_wars");
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
            .expect("query clan_wars");
        for row in rows {
            snap.clan_war_pairs.insert(row.expect("clan_wars row"));
        }
    }

    {
        let mut stmt = conn
            .prepare("SELECT boss_id, respawn_at_ms FROM raid_boss_state WHERE respawn_at_ms > 0 ORDER BY boss_id")
            .expect("prepare raid_boss_state");
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
            .expect("query raid_boss_state");
        for row in rows {
            let (boss_id, respawn_at_ms) = row.expect("raid_boss_state row");
            snap.raid_boss_respawns.insert(boss_id, respawn_at_ms);
        }
    }

    snap.cwh_bot_rows = conn
        .query_row(
            "SELECT COUNT(*) \
             FROM clan_warehouse_items w \
             JOIN clans c ON c.id = w.clanId \
             JOIN characters ch ON ch.id = c.leaderId \
             WHERE ch.username LIKE 'bot\\_%' ESCAPE '\\' AND w.amount > 0",
            [],
            |r| r.get(0),
        )
        .expect("query cwh_bot_rows");
    snap.cwh_bot_adena = conn
        .query_row(
            "SELECT COALESCE(SUM(w.amount), 0) \
             FROM clan_warehouse_items w \
             JOIN clans c ON c.id = w.clanId \
             JOIN characters ch ON ch.id = c.leaderId \
             WHERE ch.username LIKE 'bot\\_%' ESCAPE '\\' AND w.selfId = ?1 AND w.amount > 0",
            [ADENA_ITEM_ID],
            |r| r.get(0),
        )
        .expect("query cwh_bot_adena");
    snap.cwh_bot_duplicate_adena_stacks = conn
        .query_row(
            "SELECT COUNT(*) FROM ( \
                 SELECT w.clanId \
                 FROM clan_warehouse_items w \
                 JOIN clans c ON c.id = w.clanId \
                 JOIN characters ch ON ch.id = c.leaderId \
                 WHERE ch.username LIKE 'bot\\_%' ESCAPE '\\' AND w.selfId = ?1 AND w.amount > 0 \
                 GROUP BY w.clanId \
                 HAVING COUNT(*) > 1 \
             )",
            [ADENA_ITEM_ID],
            |r| r.get(0),
        )
        .expect("query cwh_bot_duplicate_adena_stacks");

    snap.clan_halls_open = conn
        .query_row(
            "SELECT COUNT(*) FROM clan_halls WHERE state = 1 AND auctionEndAt > 0",
            [],
            |r| r.get(0),
        )
        .expect("query clan_halls_open");
    snap.clan_halls_owned_by_bot = conn
        .query_row(
            "SELECT COUNT(*) \
             FROM clan_halls h \
             JOIN clans c ON c.id = h.ownerClanId \
             JOIN characters ch ON ch.id = c.leaderId \
             WHERE ch.username LIKE 'bot\\_%' ESCAPE '\\'",
            [],
            |r| r.get(0),
        )
        .expect("query clan_halls_owned_by_bot");
    snap.clan_hall_auction_end_range = conn
        .query_row(
            "SELECT MIN(auctionEndAt), MAX(auctionEndAt) FROM clan_halls WHERE state = 1 AND auctionEndAt > 0",
            [],
            |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?)),
        )
        .ok()
        .and_then(|(lo, hi)| lo.zip(hi));

    {
        let mut stmt = conn
            .prepare(
                "SELECT b.hallId, b.clanId \
                 FROM clan_hall_bids b \
                 JOIN clans c ON c.id = b.clanId \
                 JOIN characters ch ON ch.id = c.leaderId \
                 WHERE ch.username LIKE 'bot\\_%' ESCAPE '\\' \
                   AND c.level >= 2 \
                   AND b.amount > 0 \
                 ORDER BY b.hallId, b.clanId",
            )
            .expect("prepare clan_hall_bids");
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
            .expect("query clan_hall_bids");
        for row in rows {
            snap.ch_bot_bids.insert(row.expect("clan_hall_bids row"));
            snap.ch_bot_bid_rows += 1;
        }
    }

    snap.bot_enchanted_items = conn
        .query_row(
            "SELECT COUNT(*) \
             FROM items i \
             JOIN characters c ON c.id = i.characterId \
             WHERE c.username LIKE 'bot\\_%' ESCAPE '\\' AND i.enchant > 0",
            [],
            |r| r.get(0),
        )
        .expect("query bot_enchanted_items");
    snap.bot_pvp_chars = conn
        .query_row(
            "SELECT COUNT(*) \
             FROM characters \
             WHERE username LIKE 'bot\\_%' ESCAPE '\\' AND pvp > 0",
            [],
            |r| r.get(0),
        )
        .expect("query bot_pvp_chars");

    snap
}

fn current_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[test]
fn layer2_living_world_persists_and_hydrates_across_reboot() {
    let total_start = Instant::now();
    let dir = TempDirGuard::new("living_world_reboot");
    let db_path = dir.path.join("living_world.sqlite");
    let mut failures: Vec<String> = Vec::new();

    // --- Phase 1: Unseeded accelerated living-world run ---
    let mut srv1 = ServerGuard::spawn("phase1", &dir, &db_path, FAST_PROGRESS_INI, "100");
    let p1_deadline = Instant::now() + PHASE1_MILESTONE_TIMEOUT;
    let mut milestones_hit = false;
    let mut last_live = LiveSummary::default();
    let mut next_log = Instant::now();

    while Instant::now() < p1_deadline {
        if let Some(live) = fetch_live_summary(srv1.observer_port) {
            let ready = live.clans_lv2_plus >= 1
                && (live.war_declarations >= 1 || live.war_clans_nonempty >= 1)
                && !live.castle_owners.is_empty()
                && live.respawning_rbs >= 1;
            if Instant::now() >= next_log || ready {
                println!(
                    "[phase1 {:>5.1}s] bots={} clans={} (lv2+={}) warDecls={} warClans={} castlesOwned={} respRB={}",
                    total_start.elapsed().as_secs_f64(),
                    live.total_bots,
                    live.clans_total,
                    live.clans_lv2_plus,
                    live.war_declarations,
                    live.war_clans_nonempty,
                    live.castle_owners.len(),
                    live.respawning_rbs
                );
                next_log = Instant::now() + Duration::from_secs(15);
            }
            last_live = live;
            if ready {
                milestones_hit = true;
                break;
            }
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    if !milestones_hit {
        failures.push(format!(
            "Phase 1 live milestones not reached within {PHASE1_MILESTONE_TIMEOUT:?}: \
             clans_lv2+={}, war_decls={}, war_clans={}, castles_owned={}, respawning_rbs={}",
            last_live.clans_lv2_plus,
            last_live.war_declarations,
            last_live.war_clans_nonempty,
            last_live.castle_owners.len(),
            last_live.respawning_rbs
        ));
    } else {
        std::thread::sleep(PERSIST_GRACE);
        if let Some(live) = fetch_live_summary(srv1.observer_port) {
            last_live = live;
        }
    }

    let (p1_code, p1_timeout, p1_stderr) = srv1.stop_clean();
    check_stderr_hygiene("Phase 1", p1_code, p1_timeout, &p1_stderr, &mut failures);

    let p1_db = read_db_snapshot(&db_path);
    println!(
        "[phase1 db] bots={} clans={} (lv2+={}) castleRows={} castleOwners={} wars={} rbRespawns={} \
         cwhRows={} cwhAdena={} cwhDupAdena={} chOpen={} chOwnedByBot={} chBids={} botEnchanted={} botPvp={}",
        p1_db.bot_count,
        p1_db.clan_count,
        p1_db.clan_lv2_plus_count,
        p1_db.castle_rows,
        p1_db.castle_owners.len(),
        p1_db.clan_war_pairs.len(),
        p1_db.raid_boss_respawns.len(),
        p1_db.cwh_bot_rows,
        p1_db.cwh_bot_adena,
        p1_db.cwh_bot_duplicate_adena_stacks,
        p1_db.clan_halls_open,
        p1_db.clan_halls_owned_by_bot,
        p1_db.ch_bot_bid_rows,
        p1_db.bot_enchanted_items,
        p1_db.bot_pvp_chars
    );

    // Collect ALL 7 Phase 1 SQLite persistence assertions without early exit.
    if p1_db.castle_owners.is_empty() {
        failures.push(format!(
            "P1-1 castle_sieges: expected >= 1 row with positive integer ownerClanId in JSON state, \
             got 0/{} rows (live owned={}; sample={})",
            p1_db.castle_rows,
            last_live.castle_owners.len(),
            p1_db.castle_sample
        ));
    }
    if p1_db.clan_war_pairs.is_empty() {
        failures.push(format!(
            "P1-2 clan_wars: expected >= 1 persisted row, got 0 (live warDecls={}, warClans={})",
            last_live.war_declarations, last_live.war_clans_nonempty
        ));
    }
    if p1_db.raid_boss_respawns.is_empty() {
        failures.push(format!(
            "P1-3 raid_boss_state: expected >= 1 row with respawn_at_ms > 0, got 0 (live respawning={})",
            last_live.respawning_rbs
        ));
    }
    if p1_db.cwh_bot_rows < 1 {
        failures.push(
            "P1-4 clan_warehouse_items: expected >= 1 row deposited by a bot clan (amount > 0), got 0"
                .to_string(),
        );
    }
    if p1_db.ch_bot_bid_rows < 1 {
        failures.push(format!(
            "P1-5 clan_hall_bids: expected >= 1 bid by an eligible bot clan (level >= 2, amount > 0), \
             got 0 (openAuctions={}, auctionEndRange={:?})",
            p1_db.clan_halls_open, p1_db.clan_hall_auction_end_range
        ));
    }
    if p1_db.bot_enchanted_items < 1 {
        failures.push(
            "P1-6 items: expected >= 1 bot-owned item with enchant > 0, got 0".to_string(),
        );
    }
    if p1_db.bot_pvp_chars < 1 {
        failures.push(
            "P1-7 characters: expected >= 1 bot character with pvp > 0, got 0".to_string(),
        );
    }

    // --- Phase 2: Reboot against the exact same SQLite DB ---
    let mut srv2 = ServerGuard::spawn("phase2_reboot", &dir, &db_path, FAST_PROGRESS_INI, "100");
    let boot_deadline = Instant::now() + READY_TIMEOUT;
    let mut p2_boot_live: Option<LiveSummary> = None;
    while Instant::now() < boot_deadline {
        if let Some(live) = fetch_live_summary(srv2.observer_port)
            && live.native_runtime
            && live.total_bots > 0
        {
            p2_boot_live = Some(live);
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let Some(p2_boot_live) = p2_boot_live else {
        failures.push("Phase 2 reboot: observer did not publish hydrated bot population".to_string());
        let (p2_code, p2_timeout, p2_stderr) = srv2.stop_clean();
        check_stderr_hygiene("Phase 2", p2_code, p2_timeout, &p2_stderr, &mut failures);
        panic_with_failures(total_start.elapsed(), &failures);
    };

    std::thread::sleep(REBOOT_SETTLE);
    let p2_settled_live = fetch_live_summary(srv2.observer_port).unwrap_or_else(|| LiveSummary {
        generated_at_ms: p2_boot_live.generated_at_ms,
        total_bots: p2_boot_live.total_bots,
        clans_total: p2_boot_live.clans_total,
        clans_lv2_plus: p2_boot_live.clans_lv2_plus,
        war_declarations: p2_boot_live.war_declarations,
        war_clans_nonempty: p2_boot_live.war_clans_nonempty,
        castle_owners: p2_boot_live.castle_owners.clone(),
        respawning_rbs: p2_boot_live.respawning_rbs,
        native_runtime: p2_boot_live.native_runtime,
    });
    println!(
        "[phase2 boot] bots={} clans={} (lv2+={}) warDecls={} warClans={} castlesOwned={} respRB={} genAt={}",
        p2_boot_live.total_bots,
        p2_boot_live.clans_total,
        p2_boot_live.clans_lv2_plus,
        p2_boot_live.war_declarations,
        p2_boot_live.war_clans_nonempty,
        p2_boot_live.castle_owners.len(),
        p2_boot_live.respawning_rbs,
        p2_boot_live.generated_at_ms
    );
    println!(
        "[phase2 settled] bots={} clans={} (lv2+={}) warDecls={} warClans={} castlesOwned={} respRB={} genAt={}",
        p2_settled_live.total_bots,
        p2_settled_live.clans_total,
        p2_settled_live.clans_lv2_plus,
        p2_settled_live.war_declarations,
        p2_settled_live.war_clans_nonempty,
        p2_settled_live.castle_owners.len(),
        p2_settled_live.respawning_rbs,
        p2_settled_live.generated_at_ms
    );

    let (p2_code, p2_timeout, p2_stderr) = srv2.stop_clean();
    check_stderr_hygiene("Phase 2", p2_code, p2_timeout, &p2_stderr, &mut failures);

    let p2_db = read_db_snapshot(&db_path);
    println!(
        "[phase2 db] bots={} clans={} (lv2+={}) castleRows={} castleOwners={} wars={} rbRespawns={} \
         cwhRows={} cwhAdena={} cwhDupAdena={} chOpen={} chOwnedByBot={} chBids={} botEnchanted={} botPvp={}",
        p2_db.bot_count,
        p2_db.clan_count,
        p2_db.clan_lv2_plus_count,
        p2_db.castle_rows,
        p2_db.castle_owners.len(),
        p2_db.clan_war_pairs.len(),
        p2_db.raid_boss_respawns.len(),
        p2_db.cwh_bot_rows,
        p2_db.cwh_bot_adena,
        p2_db.cwh_bot_duplicate_adena_stacks,
        p2_db.clan_halls_open,
        p2_db.clan_halls_owned_by_bot,
        p2_db.ch_bot_bid_rows,
        p2_db.bot_enchanted_items,
        p2_db.bot_pvp_chars
    );

    // Phase 2 reboot hydration assertions (only enforce survival invariants for
    // metrics that actually persisted in Phase 1; report blocked checks plainly).
    if p1_db.castle_owners.is_empty() {
        println!("[phase2 skip] castle_sieges reboot check blocked by Phase 1=0");
    } else {
        for (&cid, &expected_owner) in &p1_db.castle_owners {
            if p2_boot_live.castle_owners.get(&cid) != Some(&expected_owner) {
                failures.push(format!(
                    "P2-1 castle_sieges (live boot): castle {cid} owner mismatch \
                     (phase1_db={expected_owner}, phase2_boot_live={:?})",
                    p2_boot_live.castle_owners.get(&cid)
                ));
            }
            if !p2_db.castle_owners.contains_key(&cid) {
                failures.push(format!(
                    "P2-1 castle_sieges (db): castle {cid} lost ownerClanId after reboot \
                     (phase1_db={expected_owner}, phase2_db={:?})",
                    p2_db.castle_owners.get(&cid)
                ));
            }
        }
    }

    if p1_db.clan_war_pairs.is_empty() {
        println!("[phase2 skip] clan_wars reboot check blocked by Phase 1=0");
    } else {
        if p2_db.clan_war_pairs.len() < p1_db.clan_war_pairs.len() {
            failures.push(format!(
                "P2-2 clan_wars (db): row count dropped after reboot ({} -> {})",
                p1_db.clan_war_pairs.len(),
                p2_db.clan_war_pairs.len()
            ));
        }
        if p2_boot_live.war_declarations == 0 && p2_boot_live.war_clans_nonempty == 0 {
            failures.push(
                "P2-2 clan_wars (live boot): observer reported 0 hydrated clan wars after reboot"
                    .to_string(),
            );
        }
    }

    if p1_db.raid_boss_respawns.is_empty() {
        println!("[phase2 skip] raid_boss_state reboot check blocked by Phase 1=0");
    } else {
        let still_dead_at_boot: Vec<i64> = p1_db
            .raid_boss_respawns
            .iter()
            .filter(|&(_, &respawn_at)| respawn_at > p2_boot_live.generated_at_ms)
            .map(|(&boss_id, _)| boss_id)
            .collect();
        let missing_in_p2_db: Vec<i64> = still_dead_at_boot
            .iter()
            .copied()
            .filter(|boss_id| !p2_db.raid_boss_respawns.contains_key(boss_id))
            .collect();
        if !missing_in_p2_db.is_empty() {
            failures.push(format!(
                "P2-3 raid_boss_state (db): {} unexpired boss respawn(s) wiped across reboot: {:?}",
                missing_in_p2_db.len(),
                &missing_in_p2_db[..missing_in_p2_db.len().min(5)]
            ));
        }
        let expected_min = still_dead_at_boot.len() as u64;
        if expected_min > 0 && p2_boot_live.respawning_rbs < expected_min {
            failures.push(format!(
                "P2-3 raid_boss_state (live boot): observer reported {} respawning RB(s), expected >= {expected_min}",
                p2_boot_live.respawning_rbs
            ));
        }
        let still_dead_after_settle = p1_db
            .raid_boss_respawns
            .values()
            .filter(|&&respawn_at| respawn_at > p2_settled_live.generated_at_ms)
            .count() as u64;
        if still_dead_after_settle > 0 && p2_settled_live.respawning_rbs < still_dead_after_settle {
            failures.push(format!(
                "P2-3 raid_boss_state (live settled): observer dropped to {} respawning RB(s), expected >= {still_dead_after_settle}",
                p2_settled_live.respawning_rbs
            ));
        }
    }

    if p1_db.cwh_bot_rows == 0 {
        println!("[phase2 skip] clan_warehouse_items reboot check blocked by Phase 1=0");
    } else {
        if p2_db.cwh_bot_rows < p1_db.cwh_bot_rows {
            failures.push(format!(
                "P2-4 clan_warehouse_items: bot row count dropped after reboot ({} -> {})",
                p1_db.cwh_bot_rows, p2_db.cwh_bot_rows
            ));
        }
        if p2_db.cwh_bot_adena < p1_db.cwh_bot_adena {
            failures.push(format!(
                "P2-4 clan_warehouse_items: bot adena dropped after reboot ({} -> {})",
                p1_db.cwh_bot_adena, p2_db.cwh_bot_adena
            ));
        }
        if p2_db.cwh_bot_duplicate_adena_stacks > p1_db.cwh_bot_duplicate_adena_stacks {
            failures.push(format!(
                "P2-4 clan_warehouse_items: duplicate adena stacks appeared after reboot ({} -> {})",
                p1_db.cwh_bot_duplicate_adena_stacks, p2_db.cwh_bot_duplicate_adena_stacks
            ));
        }
    }

    if p1_db.ch_bot_bid_rows == 0 {
        println!("[phase2 skip] clan_hall_bids reboot check blocked by Phase 1=0");
    } else if p2_db.ch_bot_bid_rows < p1_db.ch_bot_bid_rows
        && p2_db.clan_halls_owned_by_bot <= p1_db.clan_halls_owned_by_bot
    {
        failures.push(format!(
            "P2-5 clan_hall_bids: bid count dropped after reboot without settlement ({} -> {})",
            p1_db.ch_bot_bid_rows, p2_db.ch_bot_bid_rows
        ));
    }

    if p1_db.bot_enchanted_items == 0 {
        println!("[phase2 skip] items.enchant reboot check blocked by Phase 1=0");
    } else if p2_db.bot_enchanted_items < p1_db.bot_enchanted_items {
        failures.push(format!(
            "P2-6 items: bot enchanted item count dropped after reboot ({} -> {})",
            p1_db.bot_enchanted_items, p2_db.bot_enchanted_items
        ));
    }

    if p1_db.bot_pvp_chars == 0 {
        println!("[phase2 skip] characters.pvp reboot check blocked by Phase 1=0");
    } else if p2_db.bot_pvp_chars < p1_db.bot_pvp_chars {
        failures.push(format!(
            "P2-7 characters: bot pvp>0 count dropped after reboot ({} -> {})",
            p1_db.bot_pvp_chars, p2_db.bot_pvp_chars
        ));
    }

    if !failures.is_empty() {
        panic_with_failures(total_start.elapsed(), &failures);
    }
    println!(
        "PASS layer2_living_world_persists_and_hydrates_across_reboot in {:.2}s",
        total_start.elapsed().as_secs_f64()
    );
}

#[derive(Debug)]
struct EligibleBotHallBid {
    hall_id: i64,
    auction_end_at: i64,
    winner_clan_id: i64,
    bid_count: usize,
}

fn find_earliest_bot_hall_auction(db_path: &Path) -> Option<EligibleBotHallBid> {
    let conn = open_db_ro(db_path);
    let mut stmt = conn
        .prepare(
            "SELECT b.hallId, h.auctionEndAt, b.clanId, b.amount, b.placedAt \
             FROM clan_hall_bids b \
             JOIN clan_halls h ON h.hallId = b.hallId \
             JOIN clans c ON c.id = b.clanId \
             JOIN characters ch ON ch.id = c.leaderId \
             WHERE h.state = 1 \
               AND h.auctionEndAt > 0 \
               AND ch.username LIKE 'bot\\_%' ESCAPE '\\' \
               AND c.level >= 2 \
               AND b.amount > 0 \
             ORDER BY h.auctionEndAt ASC, b.hallId ASC, b.amount DESC, b.placedAt ASC, b.clanId ASC",
        )
        .expect("prepare bot hall bids");
    let mut rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })
        .expect("query bot hall bids");

    let (hall_id, auction_end_at, winner_clan_id, _, _) = rows.next()?.expect("first bid row");
    let mut bid_count = 1usize;
    for row in rows {
        let (hid, _, _, _, _) = row.expect("bid row");
        if hid == hall_id {
            bid_count += 1;
        } else {
            break;
        }
    }
    Some(EligibleBotHallBid {
        hall_id,
        auction_end_at,
        winner_clan_id,
        bid_count,
    })
}

#[test]
fn layer2_bot_clan_hall_bid_settles_and_survives_reboot() {
    let total_start = Instant::now();
    let dir = TempDirGuard::new("clan_hall_settle");
    let db_path = dir.path.join("clan_hall_settle.sqlite");
    let mut failures: Vec<String> = Vec::new();

    // Phase A: Live unseeded server earns adena, deposits CWH, and places a real bot CH bid
    // against the untouched 7-day C4 auction schedule.
    let mut srv1 = ServerGuard::spawn("ch_phase_a", &dir, &db_path, FAST_PROGRESS_INI, "100");
    let lv2_deadline = Instant::now() + READY_TIMEOUT + Duration::from_secs(60);
    let mut bid_deadline: Option<Instant> = None;
    let mut saw_bid = false;
    let mut last_live = LiveSummary::default();

    loop {
        if let Some(live) = fetch_live_summary(srv1.observer_port) {
            if bid_deadline.is_none() && live.clans_lv2_plus >= 1 {
                println!(
                    "[ch-phaseA {:>5.1}s] clans lv2+ reached ({}); waiting up to {CH_BID_WAIT_AFTER_LV2:?} for a real bot CH bid",
                    total_start.elapsed().as_secs_f64(),
                    live.clans_lv2_plus
                );
                bid_deadline = Some(Instant::now() + CH_BID_WAIT_AFTER_LV2);
            }
            last_live = live;
        }
        if db_path.exists() && find_earliest_bot_hall_auction(&db_path).is_some() {
            saw_bid = true;
            break;
        }
        if let Some(deadline) = bid_deadline {
            if Instant::now() >= deadline {
                break;
            }
        } else if Instant::now() >= lv2_deadline {
            break;
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    let (p1_code, p1_timeout, p1_stderr) = srv1.stop_clean();
    check_stderr_hygiene("CH Phase A", p1_code, p1_timeout, &p1_stderr, &mut failures);

    let db_after_a = read_db_snapshot(&db_path);
    let Some(auction) = find_earliest_bot_hall_auction(&db_path) else {
        failures.push(format!(
            "CH-1 clan_hall_bids: no bot clan placed a real bid on an open 7-day auction \
             (saw_bid={saw_bid}, live_clans_lv2+={}, db_clans_lv2+={}, cwh_rows={}, \
             open_auctions={}, auction_end_range={:?})",
            last_live.clans_lv2_plus,
            db_after_a.clan_lv2_plus_count,
            db_after_a.cwh_bot_rows,
            db_after_a.clan_halls_open,
            db_after_a.clan_hall_auction_end_range
        ));
        panic_with_failures(total_start.elapsed(), &failures);
    };
    println!(
        "[ch-phaseA] real bot bid found: hall={} winner_clan={} bids={} auctionEndAt={}",
        auction.hall_id, auction.winner_clan_id, auction.bid_count, auction.auction_end_at
    );

    // Phase B: Settle the expired auction through the real GameServer tick_clan_halls path
    // using an authentic future virtual timestamp (>= auctionEndAt + 60s), leaving the
    // 7-day C4 default untouched in the DB.
    let before_start_epoch_ms = current_epoch_ms();
    let root = repo_root();
    let data_dir = root.join("data");
    let world_data = Arc::new(LoadedWorldData::load_from_dir(&data_dir).expect("load C4 world data"));
    let (store, _recovery) = WorldStore::open(&db_path).expect("reopen DB for settlement");
    let store = Arc::new(Mutex::new(store));
    let mut cfg = ServerConfig::default();
    cfg.runtime.data_dir = data_dir;
    cfg.storage.db_path = db_path.clone();
    cfg.storage.checkpoint_interval_ms = 0;
    cfg.observer.enabled = false;
    cfg.bot_population.enabled = false;
    cfg.clan_simulation.enabled = false;
    cfg.sieges.enabled = false;
    cfg.seven_signs.enabled = false;
    let sim_cfg = SimulationConfig::from_server(&cfg);
    let opts = GameServerOptions {
        hostname: "127.0.0.1".to_string(),
        port: 0,
        protocol: GAME_PROTOCOL,
        tick_hz: 10,
        checkpoint_interval_ms: 0,
        ..GameServerOptions::default()
    };
    let mut gs = GameServer::start_manual_with_sim(
        opts,
        world_data,
        Arc::clone(&store),
        SessionAdmissionBook::new(),
        sim_cfg,
    )
    .expect("start manual GameServer for CH settlement");
    let target_epoch_ms = auction.auction_end_at.saturating_add(60).saturating_mul(1000);
    let virtual_now_ms = target_epoch_ms
        .saturating_sub(before_start_epoch_ms)
        .max(61_000) as u64;
    let _ = gs.step_tick_manual(0.1, virtual_now_ms);
    gs.close();
    drop(store);

    let (owner_after_settle, state_after_settle, end_after_settle, bids_after_settle) = {
        let conn = open_db_ro(&db_path);
        let row: (i64, i64, i64) = conn
            .query_row(
                "SELECT ownerClanId, state, auctionEndAt FROM clan_halls WHERE hallId = ?1",
                [auction.hall_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .expect("query settled clan_hall");
        let bids_left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM clan_hall_bids WHERE hallId = ?1",
                [auction.hall_id],
                |r| r.get(0),
            )
            .expect("query remaining bids");
        (row.0, row.1, row.2, bids_left)
    };
    if owner_after_settle != auction.winner_clan_id
        || state_after_settle != 0
        || end_after_settle != 0
        || bids_after_settle != 0
    {
        failures.push(format!(
            "CH-2 settlement mismatch for hall {}: owner={} (expected {}), state={} (expected 0), \
             auctionEndAt={} (expected 0), bidsLeft={} (expected 0)",
            auction.hall_id,
            owner_after_settle,
            auction.winner_clan_id,
            state_after_settle,
            end_after_settle,
            bids_after_settle
        ));
    }

    // Phase C: Reboot live l2-server against the exact same DB and verify ownership survives.
    let mut srv_reboot = ServerGuard::spawn("ch_phase_c_reboot", &dir, &db_path, FAST_PROGRESS_INI, "1");
    let _ = http_get_json(srv_reboot.observer_port, "/observer/api/world/status");
    std::thread::sleep(CH_REBOOT_SETTLE);
    let (p3_code, p3_timeout, p3_stderr) = srv_reboot.stop_clean();
    check_stderr_hygiene("CH Phase C reboot", p3_code, p3_timeout, &p3_stderr, &mut failures);

    let owner_after_reboot: i64 = {
        let conn = open_db_ro(&db_path);
        conn.query_row(
            "SELECT ownerClanId FROM clan_halls WHERE hallId = ?1",
            [auction.hall_id],
            |r| r.get(0),
        )
        .expect("query clan_hall after reboot")
    };
    if owner_after_reboot != auction.winner_clan_id {
        failures.push(format!(
            "CH-3 reboot persistence mismatch for hall {}: ownerClanId={owner_after_reboot}, expected {}",
            auction.hall_id, auction.winner_clan_id
        ));
    }

    if !failures.is_empty() {
        panic_with_failures(total_start.elapsed(), &failures);
    }
    println!(
        "PASS layer2_bot_clan_hall_bid_settles_and_survives_reboot in {:.2}s (hall={} owner={})",
        total_start.elapsed().as_secs_f64(),
        auction.hall_id,
        owner_after_reboot
    );
}

fn panic_with_failures(elapsed: Duration, failures: &[String]) -> ! {
    let mut msg = format!(
        "Layer 2 persistence oracle FAILED after {:.2}s ({} failure(s)):\n",
        elapsed.as_secs_f64(),
        failures.len()
    );
    for (i, f) in failures.iter().enumerate() {
        msg.push_str(&format!("  [{}] {f}\n", i + 1));
    }
    panic!("{msg}");
}
