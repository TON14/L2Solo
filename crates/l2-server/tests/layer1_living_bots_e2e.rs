#![forbid(unsafe_code)]
#![cfg(feature = "bots")]
//! Layer 1 vertical-slice live TCP E2E test with autonomous bots enabled.
//!
//! Runs against freshly bootstrapped isolated temp SQLite databases and ephemeral
//! ports with **zero SQL writes** (read-only SQLite verification only).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use l2_c4_protocol::crypto::C4XorCipher;
use l2_c4_protocol::framing::frame_packet;
use l2_c4_protocol::wire::{PacketReader, PacketWriter};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

const GAME_PROTOCOL: i32 = 656;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const READY_TIMEOUT: Duration = Duration::from_secs(20);
const GIRAN_CENTER_X: i32 = 81_920;
const GIRAN_CENTER_Y: i32 = 148_000;
const GIRAN_CENTER_Z: i32 = -3_464;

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
            "l2_layer1_e2e_{tag}_{}_{}_{nanos}",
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

struct ServerGuard {
    child: Option<Child>,
    game_port: u16,
    observer_port: u16,
    db_path: PathBuf,
}

impl ServerGuard {
    fn spawn(tag: &str, dir: &TempDirGuard, ini_body: &str) -> Self {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let repo_root = manifest_dir
            .parent()
            .and_then(Path::parent)
            .expect("resolve repo root");
        let data_dir = repo_root.join("data");
        let default_ini = repo_root.join("config").join("default.ini");
        let override_ini = dir.path.join(format!("{tag}.ini"));
        let db_path = dir.path.join(format!("{tag}.sqlite"));
        let ready_file = dir.path.join(format!("{tag}.ready.json"));
        fs::write(&override_ini, ini_body).expect("write override ini");

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_l2-server"));
        let stderr_path = dir.path.join(format!("{tag}.stderr.log"));
        let stderr_file = fs::File::create(&stderr_path).expect("create stderr log");
        cmd.env_remove("L2NODE_SHARED_CONFIG_FILE")
            .env("L2NODE_CONFIG_FILE", &override_ini)
            .arg("--config")
            .arg(&default_ini)
            .arg("--data-dir")
            .arg(&data_dir)
            .arg("--db-path")
            .arg(&db_path)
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
        let (game_port, observer_port) = loop {
            if let Ok(raw) = fs::read_to_string(&ready_file) {
                if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                    let gp = v.get("gamePort").and_then(Value::as_u64).unwrap_or(0) as u16;
                    let op = v.get("observerPort").and_then(Value::as_u64).unwrap_or(0) as u16;
                    if gp > 0 && op > 0 {
                        break (gp, op);
                    }
                }
            }
            if let Some(status) = child.try_wait().expect("poll child") {
                let err = fs::read_to_string(&stderr_path).unwrap_or_default();
                panic!("l2-server ({tag}) exited early ({status}): {err}");
            }
            assert!(Instant::now() < deadline, "timed out waiting for ready file ({tag})");
            std::thread::sleep(Duration::from_millis(50));
        };

        Self {
            child: Some(child),
            game_port,
            observer_port,
            db_path,
        }
    }
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            drop(child.stdin.take());
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if child.try_wait().ok().flatten().is_some() {
                    break;
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn open_db_ro(db_path: &Path) -> Connection {
    Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .expect("open SQLite read-only")
}

fn http_get_json(port: u16, path: &str) -> Value {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect observer");
    stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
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

struct LiveClient {
    stream: TcpStream,
    xor: C4XorCipher,
    actor_id: i32,
    logged: Vec<Vec<u8>>,
}

impl LiveClient {
    fn login_direct(game_port: u16, account: &str, char_name: &str) -> Self {
        let mut stream = TcpStream::connect(("127.0.0.1", game_port)).expect("connect game");
        stream.set_read_timeout(Some(Duration::from_millis(250))).unwrap();
        stream.set_nodelay(true).unwrap();

        let mut pv = PacketWriter::new(0x00);
        pv.write_d(GAME_PROTOCOL);
        Self::write_raw_frame(&mut stream, &pv.finish(true));

        let init = Self::read_raw_frame(&mut stream, IO_TIMEOUT).expect("KeyPacket (0x00)");
        assert!(init.first().copied() == Some(0x00) && init.len() >= 10, "expected KeyPacket");
        let mut key = [0u8; 8];
        key.copy_from_slice(&init[2..10]);
        let mut xor = C4XorCipher::new(key);
        if key != [0u8; 8] {
            xor.enable();
        }

        let mut client = Self {
            stream,
            xor,
            actor_id: 0,
            logged: Vec::new(),
        };

        // Direct zero-auth RequestAuthLogin (0x08)
        let mut al = PacketWriter::new(0x08);
        al.write_s(account).write_d(0).write_d(0);
        client.send(&al.finish(false));

        let csi = client.wait_opcode(0x13, IO_TIMEOUT).expect("CharSelectInfo (0x13)");
        let count = i32::from_le_bytes([csi[1], csi[2], csi[3], csi[4]]);
        if count == 0 {
            let mut cc = PacketWriter::new(0x0b);
            cc.write_s(char_name)
                .write_d(0)
                .write_d(0)
                .write_d(0)
                .write_d(40)
                .write_d(43)
                .write_d(30)
                .write_d(21)
                .write_d(11)
                .write_d(25)
                .write_d(0)
                .write_d(0)
                .write_d(0);
            client.send(&cc.finish(false));
            let _ = client.wait_opcode(0x19, IO_TIMEOUT).expect("CharCreateOk (0x19)");
            let _ = client.wait_opcode(0x13, IO_TIMEOUT).expect("CharSelectInfo after create");
        }

        let mut sel = PacketWriter::new(0x0d);
        sel.write_d(0).write_h(0).write_d(0).write_d(0).write_d(0);
        client.send(&sel.finish(false));
        let _ = client.wait_opcode(0x15, IO_TIMEOUT).expect("CharSelected (0x15)");

        client.send(&PacketWriter::new(0x03).finish(false));
        let ui = client.wait_opcode(0x04, IO_TIMEOUT).expect("UserInfo (0x04)");
        client.actor_id = i32::from_le_bytes([ui[13], ui[14], ui[15], ui[16]]);
        client.pump(Duration::from_millis(300));
        client
    }

    fn write_raw_frame(stream: &mut TcpStream, body: &[u8]) {
        let framed = frame_packet(body).expect("frame packet");
        stream.write_all(&framed).expect("write frame");
    }

    fn read_raw_frame(stream: &mut TcpStream, timeout: Duration) -> Option<Vec<u8>> {
        let deadline = Instant::now() + timeout;
        let mut hdr = [0u8; 2];
        let mut got = 0;
        while got < 2 {
            match stream.read(&mut hdr[got..]) {
                Ok(0) => return None,
                Ok(n) => got += n,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if Instant::now() >= deadline {
                        return None;
                    }
                }
                Err(_) => return None,
            }
        }
        let len = u16::from_le_bytes(hdr) as usize;
        if len < 2 {
            return None;
        }
        let mut body = vec![0u8; len - 2];
        let mut off = 0;
        while off < body.len() {
            match stream.read(&mut body[off..]) {
                Ok(0) => return None,
                Ok(n) => off += n,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if Instant::now() >= deadline {
                        return None;
                    }
                }
                Err(_) => return None,
            }
        }
        Some(body)
    }

    fn send(&mut self, body: &[u8]) {
        let mut enc = body.to_vec();
        self.xor.encrypt_in_place(&mut enc);
        Self::write_raw_frame(&mut self.stream, &enc);
    }

    fn send_bypass(&mut self, cmd: &str) {
        let mut w = PacketWriter::new(0x21);
        w.write_s(cmd);
        self.send(&w.finish(false));
    }

    fn say_all(&mut self, text: &str) {
        let mut w = PacketWriter::new(0x38);
        w.write_s(text).write_d(0);
        self.send(&w.finish(false));
    }

    fn action(&mut self, obj_id: i32, x: i32, y: i32, z: i32) {
        let mut w = PacketWriter::new(0x04);
        w.write_d(obj_id).write_d(x).write_d(y).write_d(z).write_c(0);
        self.send(&w.finish(false));
    }

    fn pump(&mut self, dur: Duration) {
        let deadline = Instant::now() + dur;
        while Instant::now() < deadline {
            if let Some(mut body) = Self::read_raw_frame(&mut self.stream, Duration::from_millis(80)) {
                self.xor.decrypt_in_place(&mut body);
                self.logged.push(body);
            }
        }
    }

    fn wait_opcode(&mut self, op: u8, timeout: Duration) -> Option<Vec<u8>> {
        let start_idx = self.logged.len();
        self.wait_opcode_from(start_idx, op, timeout)
    }

    fn wait_opcode_from(&mut self, from: usize, op: u8, timeout: Duration) -> Option<Vec<u8>> {
        let deadline = Instant::now() + timeout;
        let mut cursor = from;
        while Instant::now() < deadline {
            while cursor < self.logged.len() {
                if self.logged[cursor].first().copied() == Some(op) {
                    return Some(self.logged[cursor].clone());
                }
                cursor += 1;
            }
            if let Some(mut body) = Self::read_raw_frame(&mut self.stream, Duration::from_millis(120)) {
                self.xor.decrypt_in_place(&mut body);
                self.logged.push(body);
            }
        }
        None
    }

    fn open_admin(&mut self) {
        let from = self.logged.len();
        self.say_all(".admin");
        let _ = self.wait_opcode_from(from, 0x0f, IO_TIMEOUT).expect(".admin HTML");
        let _ = self.wait_opcode_from(from, 0x25, Duration::from_millis(500));
    }

    fn teleport(&mut self, x: i32, y: i32, z: i32) -> usize {
        let from = self.logged.len();
        self.send_bypass(&format!("admin-teleport {x} {y} {z}"));
        let _ = self
            .wait_opcode_from(from, 0x28, IO_TIMEOUT)
            .expect("TeleportToLocation (0x28)");
        let _ = self.wait_opcode_from(from, 0x04, IO_TIMEOUT).expect("1st UserInfo");
        let app_from = self.logged.len();
        self.send(&PacketWriter::new(0x30).finish(false));
        let _ = self.wait_opcode_from(app_from, 0x04, IO_TIMEOUT).expect("2nd UserInfo");
        self.pump(Duration::from_millis(350));
        from
    }
}

fn read_utf16_str(buf: &[u8], off: &mut usize) -> String {
    let mut chars = Vec::new();
    while *off + 1 < buf.len() {
        let u = u16::from_le_bytes([buf[*off], buf[*off + 1]]);
        *off += 2;
        if u == 0 {
            break;
        }
        chars.push(u);
    }
    String::from_utf16_lossy(&chars)
}

fn decode_char_info_summary(buf: &[u8]) -> Option<(i32, i32, i32, i32, u8, u8, String)> {
    if buf.first().copied() != Some(0x03) || buf.len() < 40 {
        return None;
    }
    let x = i32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]);
    let y = i32::from_le_bytes([buf[5], buf[6], buf[7], buf[8]]);
    let z = i32::from_le_bytes([buf[9], buf[10], buf[11], buf[12]]);
    let id = i32::from_le_bytes([buf[17], buf[18], buf[19], buf[20]]);
    // Exact byte alignment with l2_c4_protocol::entity_responses::encode_char_info:
    // name(s), 28 x d, 4 x f, 3 x d (hair, hair_color, face), title(s),
    // 5 x d (clan_id, crest_id, ally_id, ally_crest_id, 0),
    // standing(c), running(c), combat(c), dead(c), invisible(c), mount_type(c), private_store_type(c).
    let mut r = PacketReader::new_from_offset(buf, 21);
    let name = r.read_s().ok()?;
    for _ in 0..28 {
        r.read_d().ok()?;
    }
    for _ in 0..4 {
        r.read_f().ok()?;
    }
    for _ in 0..3 {
        r.read_d().ok()?;
    }
    let _ = r.read_s().ok()?; // title
    for _ in 0..5 {
        r.read_d().ok()?;
    }
    let standing = r.read_c().ok()?;
    for _ in 0..5 {
        r.read_c().ok()?;
    }
    let private_store_type = r.read_c().ok()?;
    Some((id, x, y, z, standing, private_store_type, name))
}

fn decode_items_list_contains(buf: &[u8], expected_self_id: i32) -> Option<bool> {
    if buf.first().copied() != Some(0x1b) || buf.len() < 5 {
        return None;
    }
    let count = i16::from_le_bytes([buf[3], buf[4]]).max(0) as usize;
    let mut off = 5usize;
    for _ in 0..count {
        if off + 28 > buf.len() {
            return None;
        }
        let sid = i32::from_le_bytes([buf[off + 6], buf[off + 7], buf[off + 8], buf[off + 9]]);
        let amt = u32::from_le_bytes([buf[off + 10], buf[off + 11], buf[off + 12], buf[off + 13]]);
        if sid == expected_self_id && amt >= 1 {
            return Some(true);
        }
        off += 28;
    }
    Some(false)
}

fn decode_status_update_hp(buf: &[u8]) -> Option<(i32, Option<i32>, Option<i32>)> {
    if buf.first().copied() != Some(0x0e) || buf.len() < 9 {
        return None;
    }
    let obj_id = i32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]);
    let count = i32::from_le_bytes([buf[5], buf[6], buf[7], buf[8]]).max(0) as usize;
    let mut cur_hp = None;
    let mut max_hp = None;
    let mut off = 9usize;
    for _ in 0..count {
        if off + 8 > buf.len() {
            break;
        }
        let attr_id = i32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
        let val = i32::from_le_bytes([buf[off + 4], buf[off + 5], buf[off + 6], buf[off + 7]]);
        if attr_id == 0x09 {
            cur_hp = Some(val);
        } else if attr_id == 0x0a {
            max_hp = Some(val);
        }
        off += 8;
    }
    Some((obj_id, cur_hp, max_hp))
}

fn decode_npc_info_id_and_pos(buf: &[u8]) -> Option<(i32, i32, i32, i32, i32)> {
    if buf.first().copied() != Some(0x16) || buf.len() < 32 {
        return None;
    }
    let obj_id = i32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]);
    let tmpl_id = i32::from_le_bytes([buf[5], buf[6], buf[7], buf[8]]) - 1_000_000;
    let x = i32::from_le_bytes([buf[13], buf[14], buf[15], buf[16]]);
    let y = i32::from_le_bytes([buf[17], buf[18], buf[19], buf[20]]);
    let z = i32::from_le_bytes([buf[21], buf[22], buf[23], buf[24]]);
    Some((obj_id, tmpl_id, x, y, z))
}

fn decode_html_msg(buf: &[u8]) -> Option<(i32, String)> {
    if buf.first().copied() != Some(0x0f) || buf.len() < 7 {
        return None;
    }
    let obj = i32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]);
    let mut off = 5;
    let html = read_utf16_str(buf, &mut off);
    Some((obj, html))
}

fn decode_skills_count(buf: &[u8]) -> Option<usize> {
    if buf.first().copied() != Some(0x58) || buf.len() < 5 {
        return None;
    }
    Some(i32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]).max(0) as usize)
}

#[test]
fn layer1_living_bots_giran_and_pve_e2e() {
    let dir = TempDirGuard::new("living_bots");
    let ini = r#"
[General]
maxLevel = 78
progressionPreset = x10
autoLearnSkills = false
autoClassMaster = false

[BotPopulation]
enabled = true
backgroundResolverEnabled = true
starterBotsPerRace = 8
maxBots = 48
"#;
    let srv = ServerGuard::spawn("bots", &dir, ini);
    let mut client = LiveClient::login_direct(srv.game_port, "headless_1", "HeadlessChar1");
    client.open_admin();

    // 1. Canonical C4 default mode: autoLearnSkills=false & autoClassMaster=false.
    // On EnterWorld, autoLearnSkills=false leaves only the starter creation skills (no auto-grant),
    // contrasting with layer1_auto_shortcuts_on_e2e where autoLearnSkills=true awards class skills.
    let skills_on_enter: i64 = {
        let conn = open_db_ro(&srv.db_path);
        conn.query_row(
            "SELECT COUNT(*) FROM skills s JOIN characters c ON c.id = s.characterId WHERE c.name = 'HeadlessChar1'",
            [],
            |r| r.get(0),
        )
        .expect("read initial skills count")
    };
    let sl_off = client
        .logged
        .iter()
        .find_map(|p| decode_skills_count(p))
        .expect("SkillsList (0x58) on EnterWorld");
    assert_eq!(
        sl_off as i64, skills_on_enter,
        "EnterWorld SkillsList must match persisted starter skills without autoLearnSkills"
    );
    assert!(
        skills_on_enter <= 2,
        "autoLearnSkills=false must not auto-grant extra class skills on EnterWorld (got {skills_on_enter})"
    );
    // Raise to Lv 20 via GM command (which intentionally grants GM-level skills) to verify
    // autoClassMaster=false still blocks .class and auto-class-master 1 even at Lv 20.
    let lv_from = client.logged.len();
    client.send_bypass("admin-set-level 20");
    let _ = client
        .wait_opcode_from(lv_from, 0x04, IO_TIMEOUT)
        .expect("UserInfo after lv20");
    client.pump(Duration::from_millis(300));
    let pre_cls = client.logged.len();
    client.say_all(".class");
    client.pump(Duration::from_millis(350));
    assert!(
        !client.logged[pre_cls..]
            .iter()
            .filter_map(|p| decode_html_msg(p))
            .any(|(_, h)| h.contains("auto-class-master")),
        "autoClassMaster=false must not open Class Master dialog on .class at Lv20"
    );
    let pre_bp = client.logged.len();
    client.send_bypass("auto-class-master 1");
    assert!(
        client.wait_opcode_from(pre_bp, 0x25, IO_TIMEOUT).is_some(),
        "autoClassMaster=false must refuse auto-class-master bypass at Lv20"
    );
    {
        let conn = open_db_ro(&srv.db_path);
        let class_id: i32 = conn
            .query_row("SELECT classId FROM characters WHERE name = 'HeadlessChar1'", [], |r| r.get(0))
            .expect("read classId");
        assert_eq!(class_id, 0, "autoClassMaster=false must leave classId unchanged");
    }

    // 2. Giran NPC merchant 7082 (Buy + Sell + read-only DB) & Pushkin 7300 (multisell 0xd0).
    let ga_from = client.logged.len();
    client.send_bypass("admin-give-adena HeadlessChar1 500000");
    let _ = client.wait_opcode_from(ga_from, 0x1b, IO_TIMEOUT).expect("grant adena for 7082");
    let from_7082 = client.teleport(80_518, 147_873, -3_506);
    let npc_7082 = client.logged[from_7082..]
        .iter()
        .filter_map(|p| decode_npc_info_id_and_pos(p))
        .find(|n| n.1 == 7082)
        .expect("Giran merchant 7082 in AoI");
    client.action(npc_7082.0, npc_7082.2, npc_7082.3, npc_7082.4);
    let t_from = client.logged.len();
    client.action(npc_7082.0, npc_7082.2, npc_7082.3, npc_7082.4);
    let html_7082_pkt = client.wait_opcode_from(t_from, 0x0f, IO_TIMEOUT).expect("7082 HTML");
    let (html_7082_oid, html_7082) = decode_html_msg(&html_7082_pkt).expect("decode 7082 html");
    let bl_from = client.logged.len();
    client.send_bypass("buy-shop npc");
    let pl = client.wait_opcode_from(bl_from, 0x11, IO_TIMEOUT).expect("7082 PurchaseList (0x11)");
    assert!(pl.len() >= 11 + 32, "7082 PurchaseList must contain >= 1 item");
    let pl_list_id = i32::from_le_bytes([pl[5], pl[6], pl[7], pl[8]]);
    let pl_count = i16::from_le_bytes([pl[9], pl[10]]).max(0) as usize;
    let mut best_entry: Option<(i32, i64)> = None;
    for i in 0..pl_count {
        let off = 11 + i * 32;
        if off + 32 > pl.len() { break; }
        let sid = i32::from_le_bytes([pl[off + 6], pl[off + 7], pl[off + 8], pl[off + 9]]);
        let price = u32::from_le_bytes([pl[off + 28], pl[off + 29], pl[off + 30], pl[off + 31]]) as i64;
        if price > 0 && best_entry.is_none_or(|b| price < b.1) {
            best_entry = Some((sid, price));
        }
    }
    let (pl_item_id, pl_unit_price) = best_entry.expect("7082 PurchaseList positive-price item");
    let _ = client.wait_opcode_from(bl_from, 0x25, Duration::from_millis(400));
    let (adena_pre_7082, qty_pre_7082): (i64, i64) = {
        let conn = open_db_ro(&srv.db_path);
        let a = conn.query_row(
            "SELECT COALESCE(SUM(i.amount), 0) FROM items i JOIN characters c ON c.id = i.characterId WHERE c.name = 'HeadlessChar1' AND i.selfId = 57",
            [], |r| r.get(0),
        ).unwrap();
        let q = conn.query_row(
            "SELECT COALESCE(SUM(i.amount), 0) FROM items i JOIN characters c ON c.id = i.characterId WHERE c.name = 'HeadlessChar1' AND i.selfId = ?1",
            [pl_item_id], |r| r.get(0),
        ).unwrap();
        (a, q)
    };
    // Exact 17-byte RequestBuyItem (0x1f): decode_purchase rejects 4-byte padded packets.
    let mut buy_raw = Vec::with_capacity(17);
    buy_raw.push(0x1f);
    buy_raw.extend_from_slice(&pl_list_id.to_le_bytes());
    buy_raw.extend_from_slice(&1i32.to_le_bytes());
    buy_raw.extend_from_slice(&pl_item_id.to_le_bytes());
    buy_raw.extend_from_slice(&1i32.to_le_bytes());
    let b7082_from = client.logged.len();
    client.send(&buy_raw);
    let _ = client.wait_opcode_from(b7082_from, 0x1b, IO_TIMEOUT).unwrap_or_else(|| {
        let ops: Vec<Option<u8>> = client.logged[b7082_from..].iter().map(|p| p.first().copied()).collect();
        let stderr = fs::read_to_string(dir.path.join("bots.stderr.log")).unwrap_or_default();
        let conn = open_db_ro(&srv.db_path);
        let pos: (i32, i32, i32) = conn
            .query_row("SELECT locX, locY, locZ FROM characters WHERE name = 'HeadlessChar1'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap_or((0, 0, 0));
        let item_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM items i JOIN characters c ON c.id = i.characterId WHERE c.name = 'HeadlessChar1'", [], |r| r.get(0))
            .unwrap_or(-1);
        panic!(
            "7082 buy 0x1b missing (npc={npc_7082:?} html_oid={html_7082_oid} html_len={} player_pos={pos:?} item_count={item_count} pl_len={} pl_count={pl_count} list={pl_list_id} item={pl_item_id} price={pl_unit_price} buy_len={} adena_pre={adena_pre_7082} ops={ops:?} stderr_tail={})",
            html_7082.len(),
            pl.len(),
            buy_raw.len(),
            stderr.chars().rev().take(800).collect::<String>().chars().rev().collect::<String>()
        );
    });
    let (adena_mid_7082, qty_mid_7082): (i64, i64) = {
        let conn = open_db_ro(&srv.db_path);
        let a = conn.query_row(
            "SELECT COALESCE(SUM(i.amount), 0) FROM items i JOIN characters c ON c.id = i.characterId WHERE c.name = 'HeadlessChar1' AND i.selfId = 57",
            [], |r| r.get(0),
        ).unwrap();
        let q = conn.query_row(
            "SELECT COALESCE(SUM(i.amount), 0) FROM items i JOIN characters c ON c.id = i.characterId WHERE c.name = 'HeadlessChar1' AND i.selfId = ?1",
            [pl_item_id], |r| r.get(0),
        ).unwrap();
        (a, q)
    };
    assert_eq!(adena_pre_7082 - adena_mid_7082, pl_unit_price, "7082 buy Adena delta mismatch");
    assert_eq!(qty_mid_7082, qty_pre_7082 + 1, "7082 buy item DB qty mismatch");

    let sl_from = client.logged.len();
    client.send_bypass("sell-shop");
    let sl = client.wait_opcode_from(sl_from, 0x10, IO_TIMEOUT).expect("7082 SellList (0x10)");
    let sl_count = i16::from_le_bytes([sl[9], sl[10]]).max(0) as usize;
    let mut found_sell = None;
    for i in 0..sl_count {
        let off = 11 + i * 32;
        if off + 32 > sl.len() { break; }
        let oid = i32::from_le_bytes([sl[off + 2], sl[off + 3], sl[off + 4], sl[off + 5]]);
        let sid = i32::from_le_bytes([sl[off + 6], sl[off + 7], sl[off + 8], sl[off + 9]]);
        let price = u32::from_le_bytes([sl[off + 28], sl[off + 29], sl[off + 30], sl[off + 31]]) as i64;
        if sid == pl_item_id {
            found_sell = Some((oid, sid, price));
            break;
        }
    }
    let (sell_oid, sell_sid, sell_price) = found_sell.expect("7082 SellList must include bought item");
    // Exact 21-byte RequestSellItem (0x1e): decode_sell rejects 4-byte padded packets.
    let mut sell_raw = Vec::with_capacity(21);
    sell_raw.push(0x1e);
    sell_raw.extend_from_slice(&0i32.to_le_bytes());
    sell_raw.extend_from_slice(&1i32.to_le_bytes());
    sell_raw.extend_from_slice(&sell_oid.to_le_bytes());
    sell_raw.extend_from_slice(&sell_sid.to_le_bytes());
    sell_raw.extend_from_slice(&1i32.to_le_bytes());
    let s7082_from = client.logged.len();
    client.send(&sell_raw);
    let _ = client.wait_opcode_from(s7082_from, 0x1b, IO_TIMEOUT).expect("7082 sell 0x1b");
    let (adena_post_7082, qty_post_7082): (i64, i64) = {
        let conn = open_db_ro(&srv.db_path);
        let a = conn.query_row(
            "SELECT COALESCE(SUM(i.amount), 0) FROM items i JOIN characters c ON c.id = i.characterId WHERE c.name = 'HeadlessChar1' AND i.selfId = 57",
            [], |r| r.get(0),
        ).unwrap();
        let q = conn.query_row(
            "SELECT COALESCE(SUM(i.amount), 0) FROM items i JOIN characters c ON c.id = i.characterId WHERE c.name = 'HeadlessChar1' AND i.selfId = ?1",
            [pl_item_id], |r| r.get(0),
        ).unwrap();
        (a, q)
    };
    assert_eq!(adena_post_7082 - adena_mid_7082, sell_price, "7082 sell Adena delta mismatch");
    assert_eq!(qty_post_7082, qty_pre_7082, "7082 sell item DB qty mismatch");

    let from_7300 = client.teleport(77_458, 148_169, -3_595);
    let npc_7300 = client.logged[from_7300..]
        .iter()
        .filter_map(|p| decode_npc_info_id_and_pos(p))
        .find(|n| n.1 == 7300)
        .expect("Blacksmith Pushkin 7300 in AoI");
    client.action(npc_7300.0, npc_7300.2, npc_7300.3, npc_7300.4);
    let p_from = client.logged.len();
    client.action(npc_7300.0, npc_7300.2, npc_7300.3, npc_7300.4);
    let _ = client.wait_opcode_from(p_from, 0x0f, IO_TIMEOUT).expect("7300 HTML");
    let ms_from = client.logged.len();
    client.send_bypass("multisell 7300");
    let ms = client.wait_opcode_from(ms_from, 0xd0, IO_TIMEOUT).expect("7300 MultiSell (0xd0)");
    let ms_count = i32::from_le_bytes([ms[17], ms[18], ms[19], ms[20]]);
    assert!(ms_count > 0, "Pushkin 7300 multisell must return entries");

    // 3. Giran plaza seated traders across >= 3 quadrants + live player purchase from a bot trader.
    let giran_from = client.teleport(GIRAN_CENTER_X, GIRAN_CENTER_Y, GIRAN_CENTER_Z);
    let mut store_msgs: HashMap<i32, u8> = HashMap::new();
    let mut char_infos: HashMap<i32, (i32, i32, i32, u8, u8, String)> = HashMap::new();
    let mut giran_scan = giran_from;
    let giran_deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < giran_deadline {
        client.pump(Duration::from_millis(500));
        while giran_scan < client.logged.len() {
            let pkt = &client.logged[giran_scan];
            giran_scan += 1;
            match pkt.first().copied() {
                Some(0x03) => {
                    if let Some((id, x, y, z, st, ps, name)) = decode_char_info_summary(pkt) {
                        if id != client.actor_id {
                            char_infos.insert(id, (x, y, z, st, ps, name));
                        }
                    }
                }
                Some(op @ (0x9c | 0xb9 | 0xdb)) if pkt.len() >= 5 => {
                    let id = i32::from_le_bytes([pkt[1], pkt[2], pkt[3], pkt[4]]);
                    store_msgs.insert(id, op);
                }
                _ => {}
            }
        }
        let quads: HashSet<(bool, bool)> = store_msgs
            .keys()
            .filter_map(|id| char_infos.get(id))
            .filter(|(_, _, _, standing, ps, _)| *standing == 0 && *ps != 0)
            .map(|(x, y, _, _, _, _)| (*x >= GIRAN_CENTER_X, *y >= GIRAN_CENTER_Y))
            .collect();
        if quads.len() >= 3
            && store_msgs.iter().any(|(id, &op)| {
                op == 0x9c
                    && char_infos
                        .get(id)
                        .is_some_and(|(_, _, _, st, ps, _)| *st == 0 && *ps != 0)
            })
        {
            break;
        }
    }
    let seated_traders: Vec<(i32, i32, i32, i32, u8, u8, String)> = store_msgs
        .iter()
        .filter_map(|(&id, &_op)| {
            let (x, y, z, standing, ps, name) = char_infos.get(&id)?.clone();
            Some((id, x, y, z, standing, ps, name))
        })
        .collect();
    let quadrants: HashSet<(bool, bool)> = seated_traders
        .iter()
        .filter(|t| t.4 == 0 && t.5 != 0)
        .map(|t| (t.1 >= GIRAN_CENTER_X, t.2 >= GIRAN_CENTER_Y))
        .collect();
    assert!(
        quadrants.len() >= 3,
        "expected seated Giran traders (standing=0, private_store!=0) in >=3 quadrants, got {:?} (traders={:?})",
        quadrants,
        seated_traders
    );

    let Some(&(seller_id, sx, sy, sz, _, _, _)) = seated_traders
        .iter()
        .find(|t| store_msgs.get(&t.0) == Some(&0x9c) && t.4 == 0 && t.5 != 0)
    else {
        panic!("expected at least one seated Sell trader (0x9c, standing=0) in Giran plaza");
    };
    {
        let g_from = client.logged.len();
        client.send_bypass("admin-give-adena HeadlessChar1 5000000");
        let _ = client.wait_opcode_from(g_from, 0x1b, IO_TIMEOUT).expect("admin adena");
        let _ = client.teleport(sx + 20, sy, sz);
        client.action(seller_id, sx, sy, sz);
        let l_from = client.logged.len();
        client.action(seller_id, sx, sy, sz);
        let list_pkt = client
            .wait_opcode_from(l_from, 0x9b, IO_TIMEOUT)
            .expect("PrivateStoreListSell (0x9b)");
        let after_9b = client.logged.len();
        let _ = client.wait_opcode_from(after_9b, 0x25, Duration::from_millis(600));
        assert!(list_pkt.len() >= 17 + 34, "bot seller must expose >=1 item");
        let obj_id = i32::from_le_bytes([list_pkt[21], list_pkt[22], list_pkt[23], list_pkt[24]]);
        let item_self_id = i32::from_le_bytes([list_pkt[25], list_pkt[26], list_pkt[27], list_pkt[28]]);
        let price = i32::from_le_bytes([list_pkt[43], list_pkt[44], list_pkt[45], list_pkt[46]]);
        let (adena_before, qty_before): (i64, i64) = {
            let conn = open_db_ro(&srv.db_path);
            let a = conn.query_row(
                "SELECT COALESCE(SUM(i.amount), 0) FROM items i JOIN characters c ON c.id = i.characterId WHERE c.name = 'HeadlessChar1' AND i.selfId = 57",
                [], |r| r.get(0),
            ).expect("pre adena");
            let q = conn.query_row(
                "SELECT COALESCE(SUM(i.amount), 0) FROM items i JOIN characters c ON c.id = i.characterId WHERE c.name = 'HeadlessChar1' AND i.selfId = ?1",
                [item_self_id], |r| r.get(0),
            ).expect("pre item qty");
            (a, q)
        };
        // Negative control: bogus obj_id must be refused with Adena and DB qty unchanged.
        let mut bad_buy = Vec::with_capacity(21);
        bad_buy.push(0x79);
        bad_buy.extend_from_slice(&seller_id.to_le_bytes());
        bad_buy.extend_from_slice(&1i32.to_le_bytes());
        bad_buy.extend_from_slice(&999_999_999i32.to_le_bytes());
        bad_buy.extend_from_slice(&1i32.to_le_bytes());
        bad_buy.extend_from_slice(&price.to_le_bytes());
        let neg_from = client.logged.len();
        client.send(&bad_buy);
        assert!(
            client.wait_opcode_from(neg_from, 0x25, Duration::from_millis(600)).is_some(),
            "bogus 0x79 must be explicitly refused with ActionFailed (0x25)"
        );
        let (adena_after_neg, qty_after_neg): (i64, i64) = {
            let conn = open_db_ro(&srv.db_path);
            let a = conn.query_row(
                "SELECT COALESCE(SUM(i.amount), 0) FROM items i JOIN characters c ON c.id = i.characterId WHERE c.name = 'HeadlessChar1' AND i.selfId = 57",
                [], |r| r.get(0),
            ).expect("post neg adena");
            let q = conn.query_row(
                "SELECT COALESCE(SUM(i.amount), 0) FROM items i JOIN characters c ON c.id = i.characterId WHERE c.name = 'HeadlessChar1' AND i.selfId = ?1",
                [item_self_id], |r| r.get(0),
            ).expect("post neg item qty");
            (a, q)
        };
        assert_eq!(adena_after_neg, adena_before, "bogus 0x79 must not debit Adena");
        assert_eq!(qty_after_neg, qty_before, "bogus 0x79 must not grant items");

        // Reopen the seller's store list before positive purchase (failed 0x79 may clear active trade session).
        let l2_from = client.logged.len();
        client.action(seller_id, sx, sy, sz);
        let _ = client
            .wait_opcode_from(l2_from, 0x9b, IO_TIMEOUT)
            .expect("reopen PrivateStoreListSell (0x9b)");

        // Positive control: exact 21-byte RequestPrivateStoreBuy (0x79).
        let mut buy_raw = Vec::with_capacity(21);
        buy_raw.push(0x79);
        buy_raw.extend_from_slice(&seller_id.to_le_bytes());
        buy_raw.extend_from_slice(&1i32.to_le_bytes());
        buy_raw.extend_from_slice(&obj_id.to_le_bytes());
        buy_raw.extend_from_slice(&1i32.to_le_bytes());
        buy_raw.extend_from_slice(&price.to_le_bytes());
        let b_from = client.logged.len();
        client.send(&buy_raw);
        let inv_pkt = client
            .wait_opcode_from(b_from, 0x1b, IO_TIMEOUT)
            .expect("ItemsList (0x1b) after buying from bot trader");
        assert_eq!(
            decode_items_list_contains(&inv_pkt, item_self_id),
            Some(true),
            "ItemsList (0x1b) after bot purchase must contain selfId={item_self_id}"
        );
        let (adena_after, qty_after): (i64, i64) = {
            let conn = open_db_ro(&srv.db_path);
            let a = conn.query_row(
                "SELECT COALESCE(SUM(i.amount), 0) FROM items i JOIN characters c ON c.id = i.characterId WHERE c.name = 'HeadlessChar1' AND i.selfId = 57",
                [], |r| r.get(0),
            ).expect("post adena");
            let q = conn.query_row(
                "SELECT COALESCE(SUM(i.amount), 0) FROM items i JOIN characters c ON c.id = i.characterId WHERE c.name = 'HeadlessChar1' AND i.selfId = ?1",
                [item_self_id], |r| r.get(0),
            ).expect("post item qty");
            (a, q)
        };
        assert_eq!(
            adena_before - adena_after,
            i64::from(price),
            "buying from bot trader must debit exact price {price} ({adena_before} -> {adena_after})"
        );
        assert_eq!(
            qty_after,
            qty_before + 1,
            "buying from bot trader must persist +1 of selfId={item_self_id} ({qty_before} -> {qty_after})"
        );
    }

    // 4. Live bot-vs-mob PvE combat + wall-safe movement.
    let state_json = http_get_json(srv.observer_port, "/observer/api/snapshot");
    let hunters: Vec<(i64, i32, i32, i32)> = state_json
        .get("bots")
        .and_then(Value::as_array)
        .expect("observer bots array")
        .iter()
        .filter(|b| b.get("mode").and_then(Value::as_str) == Some("hunting"))
        .filter_map(|b| {
            let id = b.get("id").and_then(Value::as_i64)?;
            let loc = b.get("loc")?;
            let x = loc.get("locX").and_then(Value::as_i64)? as i32;
            let y = loc.get("locY").and_then(Value::as_i64)? as i32;
            let z = loc.get("locZ").and_then(Value::as_i64)? as i32;
            Some((id, x, y, z))
        })
        .collect();
    assert!(!hunters.is_empty(), "expected active hunting bots in fresh world");
    let (_, hx, hy, hz) = hunters[0];
    let hunt_from = client.teleport(hx, hy, hz);
    let mut scan_idx = hunt_from;
    let mut saw_bot_ids: HashSet<i32> = HashSet::new();
    let mut saw_mob_ids: HashSet<i32> = HashSet::new();
    let mut mob_last_hp: HashMap<i32, i32> = HashMap::new();
    let mut saw_bot_attack = false;
    let mut saw_mob_retaliate = false;
    let mut saw_mob_hp_drop = false;
    let mut saw_mob_die = false;
    let mut saw_bot_move = false;
    let combat_deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < combat_deadline {
        client.pump(Duration::from_millis(400));
        while scan_idx < client.logged.len() {
            let pkt = &client.logged[scan_idx];
            scan_idx += 1;
            match pkt.first().copied() {
                Some(0x03) if pkt.len() >= 21 => {
                    let id = i32::from_le_bytes([pkt[17], pkt[18], pkt[19], pkt[20]]);
                    if id != client.actor_id {
                        saw_bot_ids.insert(id);
                    }
                }
                Some(0x16) => {
                    if let Some((oid, _, _, _, _)) = decode_npc_info_id_and_pos(pkt) {
                        saw_mob_ids.insert(oid);
                    }
                }
                Some(0x01) if pkt.len() >= 5 => {
                    let oid = i32::from_le_bytes([pkt[1], pkt[2], pkt[3], pkt[4]]);
                    if saw_bot_ids.contains(&oid) {
                        saw_bot_move = true;
                    }
                }
                Some(0x05) if pkt.len() >= 9 => {
                    let att = i32::from_le_bytes([pkt[1], pkt[2], pkt[3], pkt[4]]);
                    let tgt = i32::from_le_bytes([pkt[5], pkt[6], pkt[7], pkt[8]]);
                    if saw_bot_ids.contains(&att) && saw_mob_ids.contains(&tgt) {
                        saw_bot_attack = true;
                    } else if saw_mob_ids.contains(&att) && saw_bot_ids.contains(&tgt) {
                        saw_mob_retaliate = true;
                    }
                }
                Some(0x76) if pkt.len() >= 21 => {
                    // MagicSkillLaunched: opcode(1) + actor_id(4) + skill_id(4) + level(4) + target_count(4) + target_ids[..](4*n)
                    let att = i32::from_le_bytes([pkt[1], pkt[2], pkt[3], pkt[4]]);
                    let count = i32::from_le_bytes([pkt[13], pkt[14], pkt[15], pkt[16]]).max(0) as usize;
                    if saw_bot_ids.contains(&att) {
                        for i in 0..count {
                            let off = 17 + i * 4;
                            if off + 4 > pkt.len() {
                                break;
                            }
                            let tgt = i32::from_le_bytes([pkt[off], pkt[off + 1], pkt[off + 2], pkt[off + 3]]);
                            if saw_mob_ids.contains(&tgt) {
                                saw_bot_attack = true;
                                break;
                            }
                        }
                    }
                }
                Some(0x0e) => {
                    if let Some((oid, Some(cur_hp), max_hp_opt)) = decode_status_update_hp(pkt) {
                        if saw_mob_ids.contains(&oid) {
                            let prev = mob_last_hp.get(&oid).copied().or(max_hp_opt);
                            if prev.is_some_and(|p| cur_hp < p) {
                                saw_mob_hp_drop = true;
                            }
                            mob_last_hp.insert(oid, cur_hp);
                        }
                    }
                }
                Some(0x06) if pkt.len() >= 5 => {
                    let oid = i32::from_le_bytes([pkt[1], pkt[2], pkt[3], pkt[4]]);
                    if saw_mob_ids.contains(&oid) {
                        saw_mob_die = true;
                    }
                }
                _ => {}
            }
        }
        if saw_bot_attack && saw_mob_retaliate && saw_mob_hp_drop && saw_mob_die && saw_bot_move {
            break;
        }
    }
    println!(
        "PVE bots={} mobs={} move={saw_bot_move} attack={saw_bot_attack} retaliate={saw_mob_retaliate} hp_drop={saw_mob_hp_drop} die={saw_mob_die}",
        saw_bot_ids.len(),
        saw_mob_ids.len()
    );
    assert!(saw_bot_move, "expected AoI bot movement packets (0x01)");
    assert!(saw_bot_attack, "expected AoI bot Attack (0x05) / MagicSkillLaunched (0x76) on real mob");
    assert!(saw_mob_retaliate, "expected real mob retaliation (0x05) onto bot");
    assert!(saw_mob_hp_drop, "expected real mob StatusUpdate (0x0e) CUR_HP decrease");
    assert!(saw_mob_die, "expected real mob Die (0x06) killed by bot");

    // 5. Runtime perf gate: livePerf p95 under bots-enabled load.
    let perf = http_get_json(srv.observer_port, "/observer/api/perf");
    let tick_total = perf
        .get("subsystems")
        .and_then(|s| s.get("tick_total"))
        .expect("perf tick_total");
    let count = tick_total.get("count").and_then(Value::as_u64).unwrap_or(0);
    let p95 = tick_total
        .get("p95_ms")
        .and_then(Value::as_f64)
        .expect("perf tick_total.p95_ms");
    assert!(count > 0, "livePerf tick_total.count must be > 0");
    assert!(p95.is_finite() && p95 >= 0.0, "livePerf p95 must be finite non-negative, got {p95}");
    let budget_ms = if std::env::var("CI").is_ok() && cfg!(debug_assertions) {
        60.0
    } else {
        25.0
    };
    println!("livePerf bots=on count={count} tick_total.p95_ms={p95:.3} budget_ms={budget_ms:.1}");
    assert!(p95 <= budget_ms, "livePerf p95 ({p95:.3} ms) exceeded {budget_ms:.1}ms budget");
}

#[test]
fn layer1_auto_shortcuts_on_e2e() {
    let dir = TempDirGuard::new("auto_shortcuts");
    let ini = r#"
[General]
maxLevel = 78
progressionPreset = x10
autoLearnSkills = true
autoClassMaster = true

[BotPopulation]
enabled = false
"#;
    let srv = ServerGuard::spawn("auto_on", &dir, ini);
    let mut client = LiveClient::login_direct(srv.game_port, "headless_2", "HeadlessChar2");

    // EnterWorld with autoLearnSkills=true leaves/ensures starter class skills are present
    // (Human Fighter Lv 1 canonically has 2 starter skills).
    let sl = client
        .logged
        .iter()
        .find_map(|p| decode_skills_count(p))
        .expect("SkillsList (0x58) on EnterWorld");
    assert!(
        sl > 0,
        "autoLearnSkills=true must ensure starter class skills on EnterWorld (got {sl})"
    );

    // Level up to 20 -> Class Master dialog opens with valid Lv 20 child branches.
    client.open_admin();
    let lv_from = client.logged.len();
    client.send_bypass("admin-set-level 20");
    let _ = client.wait_opcode_from(lv_from, 0x04, IO_TIMEOUT).expect("UserInfo after lv20");
    client.pump(Duration::from_millis(300));
    let cls_from = client.logged.len();
    client.say_all(".class");
    let cm_pkt = client
        .wait_opcode_from(cls_from, 0x0f, IO_TIMEOUT)
        .expect(".class opens Class Master HTML");
    let after_cm = client.logged.len();
    let _ = client.wait_opcode_from(after_cm, 0x25, Duration::from_millis(600));
    let (_, cm_html) = decode_html_msg(&cm_pkt).expect("decode Class Master HTML");
    assert!(
        cm_html.contains("auto-class-master 1")
            && cm_html.contains("auto-class-master 4")
            && cm_html.contains("auto-class-master 7"),
        "expected Human Fighter Lv20 branches in Class Master HTML: {cm_html}"
    );

    // Negative control: invalid branch (2 = Gladiator, Lv 40!) refused with classId unchanged.
    let bad_from = client.logged.len();
    client.send_bypass("auto-class-master 2");
    assert!(
        client.wait_opcode_from(bad_from, 0x25, IO_TIMEOUT).is_some(),
        "invalid branch must be refused with ActionFailed (0x25)"
    );
    {
        let conn = open_db_ro(&srv.db_path);
        let cid: i32 = conn
            .query_row("SELECT classId FROM characters WHERE name = 'HeadlessChar2'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cid, 0, "invalid branch must leave classId=0");
    }

    // Positive control: valid branch (1 = Warrior) promotes class and auto-learns Warrior skills.
    let skills_before_transfer: i64 = {
        let conn = open_db_ro(&srv.db_path);
        conn.query_row(
            "SELECT COUNT(*) FROM skills s JOIN characters c ON c.id = s.characterId WHERE c.name = 'HeadlessChar2'",
            [],
            |r| r.get(0),
        )
        .expect("read pre-transfer skill count")
    };
    let ok_from = client.logged.len();
    client.send_bypass("auto-class-master 1");
    let _ = client.wait_opcode_from(ok_from, 0x58, IO_TIMEOUT).expect("SkillsList after transfer");
    let _ = client.wait_opcode_from(ok_from, 0x04, IO_TIMEOUT).expect("UserInfo after transfer");
    let conn = open_db_ro(&srv.db_path);
    let (class_id, skill_count): (i32, i64) = conn
        .query_row(
            "SELECT c.classId, (SELECT COUNT(*) FROM skills s WHERE s.characterId = c.id) FROM characters c WHERE c.name = 'HeadlessChar2'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("read promoted classId and skill count");
    assert_eq!(class_id, 1, "valid Lv20 branch must persist classId=1 (Warrior)");
    assert!(
        skill_count > skills_before_transfer,
        "autoLearnSkills=true must persist additional Warrior skills ({skills_before_transfer} -> {skill_count})"
    );
}

#[test]
fn layer1_auto_class_master_without_auto_learn_e2e() {
    let dir = TempDirGuard::new("auto_cm_only");
    let ini = r#"
[General]
maxLevel = 78
progressionPreset = x10
autoLearnSkills = false
autoClassMaster = true

[BotPopulation]
enabled = false
"#;
    let srv = ServerGuard::spawn("auto_cm_only", &dir, ini);
    let mut client = LiveClient::login_direct(srv.game_port, "headless_3", "HeadlessChar3");
    client.open_admin();
    let lv_from = client.logged.len();
    client.send_bypass("admin-set-level 20");
    let _ = client.wait_opcode_from(lv_from, 0x04, IO_TIMEOUT).expect("UserInfo after lv20");
    client.pump(Duration::from_millis(250));

    let skills_before: i64 = {
        let conn = open_db_ro(&srv.db_path);
        conn.query_row(
            "SELECT COUNT(*) FROM skills s JOIN characters c ON c.id = s.characterId WHERE c.name = 'HeadlessChar3'",
            [],
            |r| r.get(0),
        )
        .expect("read pre-transfer skill count")
    };
    let ok_from = client.logged.len();
    client.send_bypass("auto-class-master 1");
    let _ = client.wait_opcode_from(ok_from, 0x58, IO_TIMEOUT).expect("SkillsList after transfer");
    let _ = client.wait_opcode_from(ok_from, 0x04, IO_TIMEOUT).expect("UserInfo after transfer");

    let conn = open_db_ro(&srv.db_path);
    let (class_id, skills_after): (i32, i64) = conn
        .query_row(
            "SELECT c.classId, (SELECT COUNT(*) FROM skills s WHERE s.characterId = c.id) FROM characters c WHERE c.name = 'HeadlessChar3'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("read promoted classId and skill count");
    assert_eq!(class_id, 1, "autoClassMaster=true must promote classId=1 (Warrior)");
    assert_eq!(
        skills_after, skills_before,
        "autoLearnSkills=false must not auto-grant Warrior skills during auto-class-master transfer ({skills_before} -> {skills_after})"
    );
}

#[test]
fn decode_char_info_summary_matches_encode_char_info() {
    use l2_c4_protocol::entity_responses::{encode_char_info, CHAR_INFO_INTS_LEN};
    let mut seated_ints = [0i32; CHAR_INFO_INTS_LEN];
    seated_ints[0] = 82_000;
    seated_ints[1] = 148_500;
    seated_ints[2] = -3_464;
    seated_ints[4] = 2_000_005;
    seated_ints[7] = 55; // Bounty Hunter (non-zero MSB check if misaligned)
    seated_ints[31] = 0; // standing = 0 (sitting)
    seated_ints[35] = 1; // private_store_type = Sell (1)
    let f64s = [1.0, 1.0, 8.0, 23.0];
    let seated_pkt = encode_char_info(&seated_ints, &f64s, "ShopBot", "Selling Items", &[]);
    assert_eq!(
        decode_char_info_summary(&seated_pkt),
        Some((2_000_005, 82_000, 148_500, -3_464, 0, 1, "ShopBot".to_string()))
    );

    let mut standing_ints = seated_ints;
    standing_ints[4] = 2_000_006;
    standing_ints[31] = 1; // standing = 1 (upright)
    standing_ints[35] = 0; // no private store
    let standing_pkt = encode_char_info(&standing_ints, &f64s, "Walker", "", &[]);
    assert_eq!(
        decode_char_info_summary(&standing_pkt),
        Some((2_000_006, 82_000, 148_500, -3_464, 1, 0, "Walker".to_string()))
    );
}
