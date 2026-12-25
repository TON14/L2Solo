//! Chronicle 4 skill enchanting handlers (`0xd0:0x06`/`0xd0:0x07`, `0xfe:0x17`/`0xfe:0x18`).
//!
//! Enforces Lv76+, 3rd-class transfer (`class_id >= 88`), exact prerequisite skill level,
//! SP cost, EXP-floor preservation above Lv76, and Secret Book of Giants (`6622`) consumption.

use l2_c4_protocol::game_responses::{
    encode_action_failed, encode_console_text, encode_ex_enchant_skill_info,
    encode_ex_enchant_skill_list, ConsoleParam,
};
use l2_hot_world_core::FLAG_ALIVE;
use l2_skills_core::enchant_skill::{
    eligible_enchant_steps, enchant_step_for_target, validate_enchant_attempt,
    ENCHANT_REQ_ITEM_TYPE, SECRET_BOOK_OF_GIANTS_ID, SKILL_ENCHANT_MIN_LEVEL,
};

use crate::persistence::NewSkillSpec;

use super::npc_dialog::send_npc_html;
use super::progression::{
    load_actor_record_for_refresh, refresh_actor_after_progression_change,
    send_skills_and_shortcut_refresh,
};
use super::*;

const SYSMSG_S1_S2: i32 = 614;

fn owned_book_count(items: &[crate::persistence::ItemRecord]) -> i64 {
    items
        .iter()
        .filter(|it| it.self_id == SECRET_BOOK_OF_GIANTS_ID && it.amount > 0)
        .map(|it| it.amount)
        .sum()
}

fn send_enchant_refusal(
    sessions: &mut HashMap<u64, ConnSession>,
    conn_id: u64,
    message: &str,
    outbound: &mut Vec<OutboundCmd>,
) {
    let msg = encode_console_text(SYSMSG_S1_S2, &[ConsoleParam::Text(message)]);
    let fail = encode_action_failed();
    queue_send(sessions, conn_id, &msg, outbound);
    queue_send(sessions, conn_id, &fail, outbound);
}

fn send_enchant_skill_list_for_actor(
    store: &Arc<Mutex<WorldStore>>,
    state: &mut WorldState,
    conn_id: u64,
    char_id: i64,
    outbound: &mut Vec<OutboundCmd>,
) {
    let entries: Vec<(i32, i32, i32, i64)> = store
        .lock()
        .ok()
        .and_then(|st| {
            let ch = st.character_by_id(char_id)?;
            let owned: Vec<(i32, i32)> = st
                .skills_for_character(char_id)
                .into_iter()
                .map(|(sid, lv, _)| (sid, lv))
                .collect();
            Some(
                eligible_enchant_steps(&owned, ch.level)
                    .into_iter()
                    .map(|s| (s.skill_id, s.target_level, s.sp_cost, s.exp_cost))
                    .collect(),
            )
        })
        .unwrap_or_default();
    let pkt = encode_ex_enchant_skill_list(&entries);
    queue_send(&mut state.sessions, conn_id, &pkt, outbound);
}

/// Handles `bypass -h enchant-skill-list`: sends `ExEnchantSkillList` (`0xfe:0x17`) for Lv76+
/// 3rd-class characters, or an informational refusal below requirements.
pub(super) fn handle_bypass_enchant_skill_list(
    runtime: &GameRuntime,
    state: &mut WorldState,
    conn_id: u64,
    _parts: &[&str],
    outbound: &mut Vec<OutboundCmd>,
) {
    let Some((char_id, level, class_id)) = state.sessions.get(&conn_id).and_then(|s| {
        if s.phase != ConnPhase::InWorld {
            return None;
        }
        let a = s.actor.as_ref()?;
        Some((a.char_id, a.level, a.class_id))
    }) else {
        return;
    };
    let npc_obj_id = state.sessions.get(&conn_id).and_then(|s| s.target_id).and_then(|id| u32::try_from(id).ok()).unwrap_or(0);
    if level < SKILL_ENCHANT_MIN_LEVEL {
        send_npc_html(
            &mut state.sessions,
            conn_id,
            npc_obj_id,
            "<html><body>Skill enchanting is available starting at level 76 after completing your 3rd class transfer.</body></html>",
            outbound,
        );
        return;
    }
    if !l2_skills_core::enchant_skill::is_third_class(class_id) {
        send_npc_html(
            &mut state.sessions,
            conn_id,
            npc_obj_id,
            "<html><body>You must complete your 3rd class transfer before enchanting skills.</body></html>",
            outbound,
        );
        return;
    }
    send_enchant_skill_list_for_actor(&runtime.store, state, conn_id, char_id, outbound);
}

impl GameRuntime {
    /// Handles `RequestExEnchantSkillInfo` (`0xd0:0x06`): validates eligibility and emits
    /// `ExEnchantSkillInfo` (`0xfe:0x18`) or `ActionFailed` (`0x25`).
    pub(super) fn on_ex_enchant_skill_info(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        skill_id: i32,
        skill_level: i32,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        let Some(char_id) = state.sessions.get(&conn_id).and_then(|s| {
            if s.phase != ConnPhase::InWorld {
                return None;
            }
            Some(s.actor.as_ref()?.char_id)
        }) else {
            return;
        };
        if !u32::try_from(char_id)
            .ok()
            .and_then(|id| state.hot_world.get_entity(id))
            .is_some_and(|snap| (snap.flags & FLAG_ALIVE) != 0)
        {
            let fail = encode_action_failed();
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return;
        }
        let info_res = self.store.lock().ok().and_then(|st| {
            let ch = st.character_by_id(char_id)?;
            if ch.level < SKILL_ENCHANT_MIN_LEVEL {
                return Some(Err(l2_skills_core::enchant_skill::EnchantRejectReason::LevelTooLow));
            }
            if !l2_skills_core::enchant_skill::is_third_class(ch.class_id) {
                return Some(Err(l2_skills_core::enchant_skill::EnchantRejectReason::NotThirdClass));
            }
            let Some(step) = enchant_step_for_target(skill_id, skill_level, ch.level) else {
                return Some(Err(l2_skills_core::enchant_skill::EnchantRejectReason::UnknownStep));
            };
            let owned_lv = st
                .skills_for_character(char_id)
                .into_iter()
                .find(|&(sid, _, _)| sid == skill_id)
                .map(|(_, lv, _)| lv);
            if owned_lv != Some(step.prereq_level) {
                return Some(Err(
                    l2_skills_core::enchant_skill::EnchantRejectReason::SkillNotAtPrerequisite,
                ));
            }
            Some(Ok(step))
        });
        match info_res {
            Some(Ok(step)) => {
                let reqs: Vec<(i32, i32, i32, i32)> = if step.book_required {
                    vec![(ENCHANT_REQ_ITEM_TYPE, SECRET_BOOK_OF_GIANTS_ID as i32, 1, 0)]
                } else {
                    Vec::new()
                };
                let pkt = encode_ex_enchant_skill_info(
                    step.skill_id,
                    step.target_level,
                    step.sp_cost,
                    step.exp_cost,
                    step.rate_pct,
                    &reqs,
                );
                queue_send(&mut state.sessions, conn_id, &pkt, outbound);
            }
            Some(Err(reason)) => {
                send_enchant_refusal(&mut state.sessions, conn_id, reason.message(), outbound);
            }
            None => {
                let fail = encode_action_failed();
                queue_send(&mut state.sessions, conn_id, &fail, outbound);
            }
        }
    }

    /// Handles `RequestExEnchantSkill` (`0xd0:0x07`): validates Lv76+, 3rd class, prerequisite
    /// skill level, SP, EXP above Lv76 floor, and Secret Book of Giants (`6622`), deducts costs,
    /// rolls the C4 chance, persists the resulting skill level, and refreshes client state.
    pub(super) fn on_ex_enchant_skill(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        skill_id: i32,
        skill_level: i32,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        let Some(char_id) = state.sessions.get(&conn_id).and_then(|s| {
            if s.phase != ConnPhase::InWorld {
                return None;
            }
            Some(s.actor.as_ref()?.char_id)
        }) else {
            return;
        };
        if !u32::try_from(char_id)
            .ok()
            .and_then(|id| state.hot_world.get_entity(id))
            .is_some_and(|snap| (snap.flags & FLAG_ALIVE) != 0)
        {
            let fail = encode_action_failed();
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return;
        }
        let exp_table = self.world_data.static_world.experience();
        let min_exp_76 = exp_table.exp_for_level(SKILL_ENCHANT_MIN_LEVEL as u32).unwrap_or(0) as i64;
        let roll_pct = f64_to_i32((state.npc_world.rng.next_f64() * 100.0).floor());

        let attempt_res = {
            let Ok(mut st) = self.store.lock() else {
                return;
            };
            let Some(ch) = st.character_by_id(char_id) else {
                return;
            };
            let owned_skill = st
                .skills_for_character(char_id)
                .into_iter()
                .find(|&(sid, _, _)| sid == skill_id);
            let book_count = owned_book_count(&ch.items);
            let step = match validate_enchant_attempt(
                ch.level,
                ch.class_id,
                ch.sp,
                ch.exp,
                min_exp_76,
                owned_skill.map(|(_, lv, _)| lv),
                book_count,
                skill_id,
                skill_level,
            ) {
                Ok(s) => s,
                Err(reason) => {
                    drop(st);
                    send_enchant_refusal(&mut state.sessions, conn_id, reason.message(), outbound);
                    return;
                }
            };
            let (_, _, is_passive) = owned_skill.expect("validated owned skill");
            let skill_name = self
                .world_data
                .skill_def(u32::try_from(step.skill_id).unwrap_or(0))
                .map(|d| d.name.clone())
                .unwrap_or_else(|| format!("Skill {}", step.skill_id));
            let new_exp = ch.exp - step.exp_cost;
            // Maintain level consistency if EXP crosses below current level threshold (never below Lv76).
            let mut new_level = ch.level;
            while new_level > SKILL_ENCHANT_MIN_LEVEL
                && new_exp < exp_table.exp_for_level(u32::try_from(new_level).unwrap_or(0)).unwrap_or(0) as i64
            {
                new_level -= 1;
            }
            let book_obj_id = if step.book_required {
                let Some(obj_id) = ch
                    .items
                    .iter()
                    .find(|it| it.self_id == SECRET_BOOK_OF_GIANTS_ID && it.amount > 0)
                    .map(|it| it.id)
                else {
                    drop(st);
                    send_enchant_refusal(
                        &mut state.sessions,
                        conn_id,
                        l2_skills_core::enchant_skill::EnchantRejectReason::MissingBook.message(),
                        outbound,
                    );
                    return;
                };
                Some(obj_id)
            } else {
                None
            };
            let succeeded = roll_pct < step.rate_pct;
            let resulting_skill_level = if succeeded {
                step.target_level
            } else {
                step.base_level
            };
            let new_skill = NewSkillSpec {
                self_id: u32::try_from(step.skill_id).unwrap_or(0),
                name: skill_name.clone(),
                passive: is_passive,
                level: resulting_skill_level,
            };
            if st
                .apply_skill_enchant_atomic(
                    char_id,
                    new_level,
                    i64::from(step.sp_cost),
                    step.exp_cost,
                    min_exp_76,
                    book_obj_id,
                    &new_skill,
                )
                .is_err()
            {
                drop(st);
                let fail = encode_action_failed();
                queue_send(&mut state.sessions, conn_id, &fail, outbound);
                return;
            }
            let updated_skills = st.skills_for_character(char_id);
            (step, succeeded, skill_name, is_passive, updated_skills)
        };

        let (step, succeeded, skill_name, is_passive, updated_skills) = attempt_res;
        let resulting_skill_level = if succeeded {
            step.target_level
        } else {
            step.base_level
        };
        if let Some(session) = state.sessions.get_mut(&conn_id) {
            session
                .known_skills
                .insert(step.skill_id, (resulting_skill_level, is_passive));
        }

        if let Some(ch) = load_actor_record_for_refresh(&self.store, state, conn_id, char_id) {
            let items_pkt = build_items_list_sorted_packet(false, &ch.items);
            if let Some((_, _, user_info_pkt, _, _, _)) = refresh_actor_after_progression_change(
                &self.world_data,
                &self.store,
                state,
                conn_id,
                ch,
                outbound,
            ) {
                queue_send(&mut state.sessions, conn_id, &user_info_pkt, outbound);
            }
            if step.book_required {
                queue_send(&mut state.sessions, conn_id, &items_pkt, outbound);
            }
        }
        if let Ok(st) = self.store.lock() {
            send_skills_and_shortcut_refresh(&st, state, conn_id, char_id, &updated_skills, outbound);
        }
        let msg_text = if succeeded {
            format!(
                "Succeeded in enchanting {skill_name} to +{} (level {resulting_skill_level}).",
                step.tier
            )
        } else {
            format!(
                "Failed to enchant {skill_name}. Skill reset to base level {resulting_skill_level}."
            )
        };
        let msg = encode_console_text(SYSMSG_S1_S2, &[ConsoleParam::Text(&msg_text)]);
        queue_send(&mut state.sessions, conn_id, &msg, outbound);
        send_enchant_skill_list_for_actor(&self.store, state, conn_id, char_id, outbound);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::{AddItemSpec, NewCharacterSpec};
    use l2_c4_protocol::wire::PacketReader;
    use l2_hot_world_core::{EntitySpec, HotWorldEngine, FLAG_REAL_PLAYER};
    use l2_spatial_core::SpatialGrid2D;

    struct TempDb(std::path::PathBuf);
    impl TempDb {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let p = std::env::temp_dir().join(format!("l2_skench_{tag}_{}_{nanos}", std::process::id()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn setup_runtime(level: i32, class_id: i32, exp: i64, sp: i64, books: i64) -> (TempDb, GameRuntime, u64, i64) {
        let data_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let world_data = Arc::new(LoadedWorldData::load_from_dir(&data_dir).expect("load data"));
        let tmp = TempDb::new("se");
        let (mut store, _) = WorldStore::open(&tmp.0.join("world.sqlite")).expect("store");
        store.set_world_data(Arc::clone(&world_data));
        store.ensure_account("se_acc", "test").unwrap();
        let ch = store
            .create_character(NewCharacterSpec {
                username: "se_acc".to_string(),
                name: "SeChar".to_string(),
                class_id,
                race: 0,
                sex: 0,
                face: 0,
                hair: 0,
                hair_color: 0,
                level,
                hp: 3000.0,
                max_hp: 3000.0,
                mp: 1000.0,
                max_mp: 1000.0,
                cp: 1000.0,
                max_cp: 1000.0,
                loc_x: 82_600,
                loc_y: 148_600,
                loc_z: -3_470,
                starter_items: vec![],
                starter_skills: vec![],
                starter_shortcuts: vec![],
            })
            .unwrap();
        let char_id = ch.id;
        store.record_experience(char_id, level, exp, sp, true).unwrap();
        store
            .upsert_skills(
                char_id,
                &[NewSkillSpec {
                    self_id: 1,
                    name: "Triple Slash".to_string(),
                    passive: false,
                    level: 37,
                }],
            )
            .unwrap();
        if books > 0 {
            store
                .add_item(
                    char_id,
                    AddItemSpec {
                        self_id: SECRET_BOOK_OF_GIANTS_ID,
                        name: "Secret Book of Giants".to_string(),
                        amount: books,
                        enchant: 0,
                        slot: 0,
                        stackable: false,
                    },
                )
                .unwrap();
        }
        let ch = store.character_by_id(char_id).unwrap();
        let (_, view) = build_user_info_and_view_with_stats(&ch, &world_data, 0, true);
        let store = Arc::new(Mutex::new(store));
        let wall_clock = WallClock::new();
        let start_ms = wall_clock.now_ms();
        let mut state = WorldState {
            sim: WorldSim::default(),
            sessions: HashMap::new(),
            char_to_conn: HashMap::new(),
            hot_world: HotWorldEngine::new(DEFAULT_SPATIAL_CELL_SIZE).unwrap(),
            aoi_grid: SpatialGrid2D::new(DEFAULT_SPATIAL_CELL_SIZE).unwrap(),
            npc_world: NpcWorld::new(start_ms),
            ground_items: GroundItemWorld::new(),
            geodata: geodata::NativeGeodata::new(std::path::PathBuf::new()),
            arena_duel: None,
            clock: MultiRateClock::new(start_ms),
            wall_clock,
            tick_count: 0,
            last_committed_pos: HashMap::new(),
            last_checkpoint_ms: start_ms,
            closing: false,
            scratch_combat_conns: Vec::new(),
            aoi_online_scratch: Vec::new(),
            aoi_scratch_ids: Vec::new(),
            aoi_desired_actors: HashSet::new(),
            aoi_desired_npcs: HashSet::new(),
            aoi_desired_ground_items: HashSet::new(),
            aoi_arrived_actors: Vec::new(),
            aoi_departed_actors: Vec::new(),
            aoi_arrived_npcs: Vec::new(),
            aoi_departed_npcs: Vec::new(),
            aoi_arrived_ground_items: Vec::new(),
            aoi_departed_ground_items: Vec::new(),
        };
        let mut session = ConnSession::new([0u8; 8]);
        session.phase = ConnPhase::InWorld;
        session.known_skills.insert(1, (37, false));
        session.actor = Some(view);
        state.sessions.insert(1, session);
        state.char_to_conn.insert(char_id, 1);
        let _ = state.hot_world.upsert_entity(EntitySpec {
            entity_id: char_id as u32,
            flags: FLAG_ALIVE | FLAG_REAL_PLAYER,
            hp: 3000.0,
            max_hp: 3000.0,
            mp: 1000.0,
            max_mp: 1000.0,
            cp: 1000.0,
            max_cp: 1000.0,
            hp_regen: 2.0,
            mp_regen: 1.0,
            cp_regen: 1.0,
            x: 82_600.0,
            y: 148_600.0,
            z: -3_470.0,
            move_speed: 120.0,
            aggro_radius: 0.0,
            aggro_eligible_at_ms: 0,
            lod_tier: 0,
        });
        let runtime = GameRuntime {
            opts: GameServerOptions::default(),
            world_data,
            store,
            admissions: SessionAdmissionBook::new(),
            state: Mutex::new(state),
            tcp: Mutex::new(None),
            tick_stop: (Mutex::new(false), Condvar::new()),
            perf: Default::default(),
        };
        (tmp, runtime, 1, char_id)
    }

    fn packets(out: &[OutboundCmd]) -> Vec<Vec<u8>> {
        out.iter()
            .filter_map(|c| match c {
                OutboundCmd::Send(_, f) if f.len() >= 2 => Some(f[2..].to_vec()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn skill_enchant_refuses_below_lv76_missing_sp_and_missing_book_then_succeeds() {
        let data_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let wd = LoadedWorldData::load_from_dir(&data_dir).unwrap();
        let exp78 = wd.static_world.experience().exp_for_level(78).unwrap() as i64;
        let exp75 = wd.static_world.experience().exp_for_level(75).unwrap() as i64;

        // 1. Below Lv76 refused.
        let (_t1, rt_low, conn, cid_low) = setup_runtime(75, 88, exp75, 500_000, 1);
        let mut out = Vec::new();
        {
            let mut st_low = rt_low.state.lock().unwrap();
            rt_low.on_ex_enchant_skill_info(&mut st_low, conn, 1, 101, &mut out);
            assert!(packets(&out).iter().any(|p| p[0] == 0x25));
            assert!(packets(&out).iter().all(|p| p[0] != 0xfe));
            out.clear();
            rt_low.on_ex_enchant_skill(&mut st_low, conn, 1, 101, &mut out);
            assert!(packets(&out).iter().any(|p| p[0] == 0x25));
        }
        assert_eq!(rt_low.store.lock().unwrap().skills_for_character(cid_low)[0].1, 37);

        // 2. Lv78 + missing SP refused without consuming book.
        let (_t2, rt_nosp, conn, cid_nosp) = setup_runtime(78, 88, exp78, 50_000, 1);
        out.clear();
        {
            let mut st_nosp = rt_nosp.state.lock().unwrap();
            rt_nosp.on_ex_enchant_skill(&mut st_nosp, conn, 1, 101, &mut out);
        }
        assert!(packets(&out).iter().any(|p| p[0] == 0x25));
        {
            let st = rt_nosp.store.lock().unwrap();
            let ch = st.character_by_id(cid_nosp).unwrap();
            assert_eq!(ch.sp, 50_000);
            assert_eq!(owned_book_count(&ch.items), 1);
        }

        // 3. Lv78 + missing Book refused without deducting SP/EXP.
        let (_t3, rt_nobook, conn, cid_nobook) = setup_runtime(78, 88, exp78, 500_000, 0);
        out.clear();
        {
            let mut st_nobook = rt_nobook.state.lock().unwrap();
            rt_nobook.on_ex_enchant_skill(&mut st_nobook, conn, 1, 101, &mut out);
        }
        assert!(packets(&out).iter().any(|p| p[0] == 0x25));
        {
            let st = rt_nobook.store.lock().unwrap();
            let ch = st.character_by_id(cid_nobook).unwrap();
            assert_eq!(ch.sp, 500_000);
            assert_eq!(ch.exp, exp78);
        }

        // 4. Valid Lv78 Duelist with SP & Book: info returns 0xfe:0x18; attempt deducts SP/EXP/Book.
        let (_t4, rt, conn, cid) = setup_runtime(78, 88, exp78, 500_000, 3);
        out.clear();
        {
            let mut st_ok = rt.state.lock().unwrap();
            rt.on_ex_enchant_skill_info(&mut st_ok, conn, 1, 101, &mut out);
            let info = packets(&out).into_iter().find(|p| p[0] == 0xfe).expect("0xfe:0x18 info");
            let mut r = PacketReader::new(&info);
            assert_eq!(r.read_h().unwrap(), 0x18);
            assert_eq!(r.read_d().unwrap(), 1);
            assert_eq!(r.read_d().unwrap(), 101);
            assert_eq!(r.read_d().unwrap(), 100_000);
            assert_eq!(r.read_q().unwrap(), 2_000_000);
            assert_eq!(r.read_d().unwrap(), 97);

            let mut enchanted = false;
            let mut total_attempts = 0i64;
            for _ in 0..3 {
                out.clear();
                total_attempts += 1;
                rt.on_ex_enchant_skill(&mut st_ok, conn, 1, 101, &mut out);
                let st = rt.store.lock().unwrap();
                let ch = st.character_by_id(cid).unwrap();
                assert_eq!(ch.sp, 500_000 - 100_000 * total_attempts);
                assert_eq!(ch.exp, exp78 - 2_000_000 * total_attempts);
                assert_eq!(owned_book_count(&ch.items), 3 - total_attempts);
                if st.skills_for_character(cid).into_iter().find(|&(sid, _, _)| sid == 1).unwrap().1 == 101 {
                    enchanted = true;
                    break;
                }
            }
            assert!(enchanted, "expected +1 (level 101) within 3 attempts at 97%");
        }
    }
}
