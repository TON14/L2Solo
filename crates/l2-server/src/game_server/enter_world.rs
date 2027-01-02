//! EnterWorld handler.

use l2_c4_protocol::game_responses::{
    encode_console_text, encode_party_small_window_delete_all, encode_sunrise, encode_sunset,
};
use l2_c4_protocol::social_responses::{encode_etc_status_update, encode_npc_html};

use super::clan::{broadcast_relation_changed_for, build_clan_login_packets};
use super::*;

const COMMON_CRAFT_SKILL_ID: u32 = 1322;
const CREATE_COMMON_ITEM_SKILL_ID: u32 = 1320;
const EXPAND_INVENTORY_SKILL_ID: i32 = 1372;

/// `PledgeShowInfoUpdate` + `PledgeShowMemberListAll` pair sent on login.
type ClanLoginPackets = Option<(Vec<u8>, Vec<u8>)>;

pub(super) fn common_craft_level(character_level: i32) -> i32 {
    l2_items_core::store_craft::common_craft_level(character_level)
}

/// Mirror `Skillset.reconcileAutomaticSkills` / `CommonCraftSkills.automaticSkills(level)`.
fn reconcile_automatic_skills(
    store: &mut WorldStore,
    world_data: &LoadedWorldData,
    character_id: i64,
    character_level: i32,
) -> Vec<(i32, i32, bool)> {
    let owned = store.skills_for_character(character_id);
    let craft_level = common_craft_level(character_level);
    let mut desired = Vec::with_capacity(2);
    desired.push((COMMON_CRAFT_SKILL_ID, 1));
    if craft_level > 0 {
        desired.push((CREATE_COMMON_ITEM_SKILL_ID, craft_level));
    }

    let mut missing = Vec::new();
    for (self_id, req_level) in desired {
        let already_known = owned
            .iter()
            .find(|&&(id, _, _)| id == self_id as i32)
            .is_some_and(|&(_, lv, _)| lv >= req_level);
        if already_known {
            continue;
        }
        let Some(def) = world_data.skill_def(self_id) else {
            continue;
        };
        let Some(resolved_level) = def.resolve_level(req_level) else {
            continue;
        };
        missing.push(NewSkillSpec {
            self_id,
            name: def.name.clone(),
            passive: def.passive,
            level: resolved_level,
        });
    }

    if missing.is_empty() {
        return owned;
    }
    if store.upsert_skills(character_id, &missing).is_ok() {
        store.skills_for_character(character_id)
    } else {
        owned
    }
}

impl GameRuntime {
    pub(super) fn on_enter_world(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        let (username, char_id) = match state.sessions.get(&conn_id) {
            Some(s) if s.phase == ConnPhase::Lobby => match (s.username.clone(), s.selected_char_id) {
                (Some(u), Some(cid)) => (u, cid),
                _ => return,
            },
            _ => return,
        };

        let epoch_login_ms = state.epoch_now_ms();
        // Despawn any prior live session for this character BEFORE loading its
        // snapshot so reconnect sees the flushed vitals, location, and WAL state.
        // Only pre-check ownership when another live connection holds this char_id.
        if let Some(&prev_conn) = state.char_to_conn.get(&char_id) {
            if prev_conn != conn_id {
                let authorized = {
                    let Ok(st) = self.store.lock() else {
                        return;
                    };
                    st.character_by_id(char_id)
                        .is_some_and(|c| c.username.eq_ignore_ascii_case(&username))
                };
                if !authorized {
                    let fail = encode_action_failed();
                    queue_send(&mut state.sessions, conn_id, &fail, outbound);
                    return;
                }
                despawn_session_actor(state, &self.store, prev_conn, outbound);
            }
        }

        let ch_opt = {
            let Ok(mut st) = self.store.lock() else {
                return;
            };
            let Some(mut ch) = st
                .character_by_id(char_id)
                .filter(|c| c.username.eq_ignore_ascii_case(&username))
            else {
                drop(st);
                let fail = encode_action_failed();
                queue_send(&mut state.sessions, conn_id, &fail, outbound);
                return;
            };
            if let Ok(rows) = st.refresh_recommendations(&[ch.id], epoch_login_ms)
                && let Some(&(_, eval_score, rec_remain)) = rows.first()
            {
                ch.eval_score = eval_score;
                ch.rec_remain = rec_remain;
            }
            Some(ch)
        };
        let Some(mut ch) = ch_opt else {
            return;
        };
        if !super::items::revalidate_actor_castle_regalia(
            state,
            &self.store,
            &self.world_data,
            None,
            ch.id,
            outbound,
        )
        .is_empty()
        {
            let Ok(st) = self.store.lock() else {
                return;
            };
            if let Some(reloaded) = st.character_by_id(ch.id) {
                ch.items = reloaded.items;
            }
        }

        let auto_learn_skills = state.sim.config.general.auto_learn_skills;
        let auto_class_master = state.sim.config.general.auto_class_master;
        let (
            skills,
            recipes,
            skills_pkt,
            shortcut_pkt,
            expand_inv_level,
            effects_json,
            skill_cooldowns_json,
            macros,
            henna_symbols,
            friend_ids,
            blocked_ids,
            all_block,
        ) = {
            let Ok(mut st) = self.store.lock() else {
                return;
            };
            let mut skills = if auto_learn_skills {
                super::progression::award_skills_for_class_and_level(
                    &mut st,
                    &self.world_data,
                    ch.id,
                    ch.class_id,
                    ch.level,
                )
            } else {
                reconcile_automatic_skills(&mut st, &self.world_data, ch.id, ch.level)
            };
            let is_lv4_leader = ch.clan_id > 0
                && st
                    .clan_by_id(ch.clan_id)
                    .is_some_and(|c| c.leader_id == ch.id && c.level >= l2_siege_core::rules::MIN_CLAN_LEVEL);
            if is_lv4_leader {
                let specs: Vec<crate::persistence::NewSkillSpec> =
                    super::clan::CLAN_SIEGE_LEADER_SKILLS
                        .iter()
                        .map(|&(self_id, name)| crate::persistence::NewSkillSpec {
                            self_id: self_id as u32,
                            name: name.to_string(),
                            passive: false,
                            level: 1,
                        })
                        .collect();
                if st.upsert_skills(ch.id, &specs).is_ok() {
                    skills = st.skills_for_character(ch.id);
                }
            } else if skills.iter().any(|s| {
                super::clan::CLAN_SIEGE_LEADER_SKILLS
                    .iter()
                    .any(|&(id, _)| s.0 == id)
            }) {
                let ids: [i32; 2] = [
                    super::clan::CLAN_SIEGE_LEADER_SKILLS[0].0,
                    super::clan::CLAN_SIEGE_LEADER_SKILLS[1].0,
                ];
                if st.delete_skills(ch.id, &ids).is_ok() {
                    skills = st.skills_for_character(ch.id);
                }
            }
            let recipes = st.fetch_character_recipes(ch.id);
            let shortcuts = st.shortcuts_for_character(ch.id);
            let macros = st.fetch_macros(ch.id);
            let effects_json = st.fetch_character_effects(ch.id);
            let skill_cooldowns_json = st.fetch_character_skill_cooldowns(ch.id);
            let Ok(henna_rows) = st.list_character_hennas(ch.id) else {
                drop(st);
                let fail = encode_action_failed();
                queue_send(&mut state.sessions, conn_id, &fail, outbound);
                return;
            };
            let henna_symbols: Vec<i32> = henna_rows.into_iter().map(|(_, sym)| sym).collect();
            let friend_ids: HashSet<i64> = st
                .list_friends(ch.id)
                .unwrap_or_default()
                .into_iter()
                .map(|(fid, _)| fid)
                .collect();
            let (blocked_rows, all_block) = st.load_blocks(ch.id).unwrap_or_default();
            let blocked_ids: HashSet<i64> = blocked_rows.into_iter().map(|(bid, _)| bid).collect();
            let expand_1372 = skills
                .iter()
                .find(|&&(id, _, _)| id == EXPAND_INVENTORY_SKILL_ID)
                .map_or(0, |&(_, lv, _)| lv);
            let extra_332 = skills
                .iter()
                .find(|&&(id, _, _)| id == crate::warehouse_limits::EXTRA_INVENTORY_SKILL_ID)
                .map_or(0, |&(_, lv, _)| lv);
            let expand_inv = crate::warehouse_limits::effective_expand_inventory_level(
                expand_1372,
                extra_332,
            );
            let armor_set_ids = armor_set_skill_ids_for_items(&ch.items);
            let skills_pkt = build_skills_list_packet(&skills, &armor_set_ids);
            let sc_pkt = build_shortcut_init_packet(&shortcuts, &skills);
            (
                skills,
                recipes,
                skills_pkt,
                sc_pkt,
                expand_inv,
                effects_json,
                skill_cooldowns_json,
                macros,
                henna_symbols,
                friend_ids,
                blocked_ids,
                all_block,
            )
        };

        let now_ms = state.wall_clock.now_ms();
        let mut next_seq = state.npc_world.next_effect_seq;
        let mut restored_effects =
            super::effects::restore_effects_from_json(&effects_json, now_ms, &mut next_seq);
        super::henna::sync_henna_passive_effect(
            &self.world_data,
            &mut restored_effects,
            &henna_symbols,
        );
        state.npc_world.next_effect_seq = next_seq;
        let mods = super::effects::compute_modifiers(&restored_effects, now_ms);
        let abnormal_mask = super::effects::compute_abnormal_mask(&restored_effects, now_ms);
        let expertise_penalty =
            super::stat_sources::expertise_penalty_grade(&self.world_data, &ch);
        let has_restored_effects = !restored_effects.is_empty();
        let abn_pkt = if has_restored_effects {
            Some(super::effects::build_abnormal_status_update_packet(
                &restored_effects,
                now_ms,
            ))
        } else {
            None
        };
        let short_buff_pkt = if has_restored_effects {
            Some(super::effects::build_short_buff_status_update_packet(
                &restored_effects,
                now_ms,
            ))
        } else {
            None
        };

        let is_dead = ch.hp <= 0.0;
        let on_boat = state.sim.vehicles.boat_id_for_char(ch.id) != 0;
        let in_water = !is_dead
            && !on_boat
            && super::movement::is_point_in_water(
                &mut state.geodata,
                &self.world_data.water_zones,
                ch.loc_x,
                ch.loc_y,
                ch.loc_z,
                false,
            );
        if !is_dead && !on_boat && !in_water {
            let in_virtual = state.geodata.is_in_virtual_obstacle(ch.loc_x, ch.loc_y);
            let loaded = state.geodata.has_region_for(ch.loc_x, ch.loc_y);
            if in_virtual || loaded {
                let gz = if loaded {
                    state.geodata.floor_z(ch.loc_x, ch.loc_y, ch.loc_z)
                } else {
                    None
                };
                if in_virtual {
                    if let Some((nx, ny, nz)) = state.geodata.nearest_walkable_point(
                        ch.loc_x,
                        ch.loc_y,
                        gz.unwrap_or(ch.loc_z),
                    ) {
                        ch.loc_x = nx;
                        ch.loc_y = ny;
                        ch.loc_z = nz;
                    }
                } else if let Some(fz) = gz {
                    if (fz - ch.loc_z).abs() <= 128 {
                        if state.geodata.is_walkable_stand_point(ch.loc_x, ch.loc_y, fz) {
                            ch.loc_z = fz;
                        } else if let Some((nx, ny, nz)) =
                            state.geodata.nearest_walkable_point(ch.loc_x, ch.loc_y, fz)
                        {
                            ch.loc_x = nx;
                            ch.loc_y = ny;
                            ch.loc_z = nz;
                        }
                    } else if ch.loc_z < fz {
                        if let Some((nx, ny, nz)) =
                            state.geodata.nearest_walkable_point(ch.loc_x, ch.loc_y, fz)
                        {
                            ch.loc_x = nx;
                            ch.loc_y = ny;
                            ch.loc_z = nz;
                        }
                    } else if let Some(ray_z) = state.geodata.ground_z_raycast(
                        ch.loc_x,
                        ch.loc_y,
                        ch.loc_z,
                        l2_geodata_core::WYVERN_DISMOUNT_RAY_MAX_DROP_U,
                    ) {
                        if (ch.loc_z - ray_z) > 128 {
                            if super::movement::is_point_in_water(
                                &mut state.geodata,
                                &self.world_data.water_zones,
                                ch.loc_x,
                                ch.loc_y,
                                ray_z,
                                false,
                            ) {
                                ch.loc_z = super::movement::query_water_surface_height(
                                    &state.geodata,
                                    &self.world_data.water_zones,
                                    ch.loc_x,
                                    ch.loc_y,
                                    ray_z,
                                    0,
                                    state.geodata.uses_l2g2_format(),
                                )
                                .map_or(ray_z, |sh| sh.floor() as i32);
                            } else if state.geodata.is_walkable_stand_point(ch.loc_x, ch.loc_y, ray_z)
                            {
                                ch.loc_z = ray_z;
                            } else if let Some((nx, ny, nz)) =
                                state.geodata.nearest_walkable_point(ch.loc_x, ch.loc_y, ray_z)
                            {
                                ch.loc_x = nx;
                                ch.loc_y = ny;
                                ch.loc_z = nz;
                            } else {
                                ch.loc_z = ray_z;
                            }
                        }
                    } else if !state.geodata.is_walkable_stand_point_with_z_diff(
                        ch.loc_x,
                        ch.loc_y,
                        ch.loc_z,
                        u32::MAX,
                    ) && let Some((nx, ny, nz)) =
                        state.geodata.nearest_walkable_point(ch.loc_x, ch.loc_y, fz)
                    {
                        ch.loc_x = nx;
                        ch.loc_y = ny;
                        ch.loc_z = nz;
                    }
                } else if loaded
                    && let Some(ray_z) = state.geodata.ground_z_raycast(
                        ch.loc_x,
                        ch.loc_y,
                        ch.loc_z,
                        l2_geodata_core::WYVERN_DISMOUNT_RAY_MAX_DROP_U,
                    )
                {
                    if super::movement::is_point_in_water(
                        &mut state.geodata,
                        &self.world_data.water_zones,
                        ch.loc_x,
                        ch.loc_y,
                        ray_z,
                        false,
                    ) {
                        ch.loc_z = super::movement::query_water_surface_height(
                            &state.geodata,
                            &self.world_data.water_zones,
                            ch.loc_x,
                            ch.loc_y,
                            ray_z,
                            0,
                            state.geodata.uses_l2g2_format(),
                        )
                        .map_or(ray_z, |sh| sh.floor() as i32);
                    } else if state.geodata.is_walkable_stand_point(ch.loc_x, ch.loc_y, ray_z) {
                        ch.loc_z = ray_z;
                    } else if let Some((nx, ny, nz)) =
                        state.geodata.nearest_walkable_point(ch.loc_x, ch.loc_y, ray_z)
                    {
                        ch.loc_x = nx;
                        ch.loc_y = ny;
                        ch.loc_z = nz;
                    } else {
                        ch.loc_z = ray_z;
                    }
                }
            }
        }

        let (user_info_pre_pkt, _) =
            build_user_info_and_view_with_stats(&ch, &self.world_data, expand_inv_level, false);
        super::olympiad::sync_char_caches_from_store(&self.store, state, ch.id);
        let (is_noble, is_hero) = super::olympiad::actor_noble_hero_flags(state, ch.id);
        let is_night = super::world_time::is_game_night(state.epoch_now_ms());
        let restored_cubics = super::summon::restore_saved_cubics_for_char(
            &self.store,
            state,
            ch.id,
            now_ms,
        );
        let restored_cubic_ids: Vec<i16> = restored_cubics.iter().map(|c| c.cubic_id).collect();
        let stat_ctx = PlayerStatContext {
            expand_inventory_level: expand_inv_level,
            use_computed_stats: true,
            private_store_type: 0,
            seated: false,
            walking: false,
            moving: false,
            mods: &mods,
            abnormal_mask,
            effects: &restored_effects,
            now_ms,
            pvp_flag: 0,
            siege_relation: super::siege::relation_bits(
                state,
                ch.clan_id,
                f64::from(ch.loc_x),
                f64::from(ch.loc_y),
                f64::from(ch.loc_z),
                None,
            ),
            is_noble,
            is_hero,
            is_night: Some(is_night),
            mount_npc_id: 0,
            cubics: &restored_cubic_ids,
        };
        let (user_info_post_pkt, view, calc_max_hp, calc_max_mp, eff_max_cp) =
            build_user_info_and_view_with_context(&ch, &self.world_data, &stat_ctx);
        let weight_penalty = view.weight_penalty;
        let login_max_item_id = ch.items.iter().map(|it| it.id).max().unwrap_or(0);
        let items_pkt = build_items_list_sorted_packet(false, &ch.items);

        let entity_id = ch.id as u32;
        let is_dead = ch.hp <= 0.0;
        let flags = if is_dead {
            FLAG_REAL_PLAYER
        } else {
            FLAG_ALIVE | FLAG_REAL_PLAYER
        };
        let clamped_hp = if is_dead { 0.0 } else { ch.hp.min(calc_max_hp) };
        let (login_hp_mul, login_mp_mul) = if ch.clan_id > 0 {
            self.store
                .lock()
                .ok()
                .map(|st| {
                    super::clan_hall::clan_hall_regen_multipliers_for_actor(
                        &self.world_data,
                        &st,
                        ch.clan_id,
                        ch.loc_x,
                        ch.loc_y,
                        ch.loc_z,
                        state.epoch_now_ms() / 1000,
                    )
                })
                .unwrap_or((1.0, 1.0))
        } else {
            (1.0, 1.0)
        };
        let _ = state.hot_world.upsert_entity(EntitySpec {
            entity_id,
            flags,
            hp: clamped_hp as f32,
            max_hp: calc_max_hp as f32,
            mp: ch.mp.min(calc_max_mp) as f32,
            max_mp: calc_max_mp as f32,
            cp: ch.cp.min(eff_max_cp) as f32,
            max_cp: eff_max_cp as f32,
            hp_regen: (view.hp_regen_per_s * login_hp_mul) as f32,
            mp_regen: (view.mp_regen_per_s * login_mp_mul) as f32,
            cp_regen: view.cp_regen_per_s as f32,
            x: ch.loc_x as f32,
            y: ch.loc_y as f32,
            z: ch.loc_z as f32,
            move_speed: view.run_speed as f32,
            aggro_radius: 0.0,
            aggro_eligible_at_ms: 0,
            lod_tier: 0,
        });
        state
            .aoi_grid
            .upsert(entity_id, f64::from(ch.loc_x), f64::from(ch.loc_y));
        state
            .last_committed_pos
            .insert(ch.id, (ch.loc_x, ch.loc_y, ch.loc_z));
        state.char_to_conn.insert(ch.id, conn_id);

        if let Some(session) = state.sessions.get_mut(&conn_id) {
            session.phase = ConnPhase::InWorld;
            session.teleport_pending_until_ms = 0;
            session.pending_appear = None;
            session.awaiting_initial_appear = true;
            session.target_id = None;
            session.active_npc_talk = None;
            session.active_admin_panel = false;
            session.admin_buff_active = false;
            session.active_npc_shop = None;
            session.active_npc_sell_shop = None;
            session.active_warehouse = None;
            session.active_multisell = None;
            session.manufacture_shop = None;
            session.viewed_manufacture_crafter = None;
            session.private_store = None;
            session.active_merchant_trade = None;
            session.quest_states.clear();
            session.quest_states_loaded = false;
            session.login_max_item_id = login_max_item_id;
            session.known_actors.clear();
            session.known_bots.clear();
            session.known_npcs.clear();
            session.known_ground_items.clear();
            session.known_skills.clear();
            session.skill_reuse_until.clear();
            session.skill_reuse_duration_ms.clear();
            session.skill_reuse_level.clear();
            session.auto_soulshots.clear();
            session.soulshot_loaded = false;
            session.soulshot_state = 0;
            session.spiritshot_loaded = false;
            session.blessed_spiritshot_loaded = false;
            session.last_regen_broadcast_ms = Some(now_ms);
            session.walking = false;
            session.in_water = false;
            session.liquid_status = l2_geodata_core::LiquidStatus::Dry;
            session.drown_at_ms = None;
            session.next_drown_tick_ms = None;
            for (self_id, level, passive) in skills {
                session.known_skills.insert(self_id, (level, passive));
            }
            super::skills_list::restore_skill_cooldowns(
                session,
                &skill_cooldowns_json,
                now_ms,
            );
            session.dwarven_recipes.clear();
            session.common_recipes.clear();
            for (recipe_id, recipe_type) in recipes {
                if recipe_type == "dwarven" {
                    session.dwarven_recipes.push(recipe_id);
                } else {
                    session.common_recipes.push(recipe_id);
                }
            }
            session.active_enchant_item = None;
            session.player_approach = None;
            session.skill_approach = None;
            session.pickup_approach = None;
            session.teleport_pending_until_ms = 0;
            session.next_effect_expiry_ms = super::effects::next_expiry_ms(&restored_effects);
            session.effects = restored_effects;
            session.henna_symbols = henna_symbols.clone();
            session.friend_ids = friend_ids.clone();
            session.blocked_ids = blocked_ids;
            session.all_block = all_block;
            session.pending_friend_invite = None;
            session.recent_chat_ms.clear();
            session.hero_voice_next_ms = 0;
            super::toggle_skills::rebuild_toggle_states_from_effects(
                &self.world_data,
                session,
                now_ms,
            );
            session.expertise_penalty = expertise_penalty;
            session.weight_penalty = weight_penalty;
            session.pending_death_effect_recompute = false;
            session.cubics = restored_cubics;
            session.combat.reset();
            session.actor = Some(view);
        }
        let skill_cool_time_pkt = state
            .sessions
            .get(&conn_id)
            .map(|session| {
                encode_skill_cool_time(&super::skills_list::build_skill_cool_time_entries(
                    session, now_ms,
                ))
            })
            .unwrap_or_else(|| encode_skill_cool_time(&[]));

        // Clan login window, enabled clan notice popup, and relation mask for the final self broadcast.
        let (clan_window, entering_clan_leader, clan_notice_pkt): (
            ClanLoginPackets,
            Option<i64>,
            Option<Vec<u8>>,
        ) = if ch.clan_id == 0 {
            (None, None, None)
        } else {
            let Ok(store) = self.store.lock() else {
                return;
            };
            let clan = store.clan_by_id(ch.clan_id);
            let leader = clan.as_ref().map(|c| c.leader_id);
            let window = build_clan_login_packets(
                &store,
                state,
                ch.clan_id,
                ch.id,
                ch.level,
                u64::try_from(state.epoch_now_ms()).unwrap_or(0),
            );
            let notice_pkt = store
                .get_clan_notice(ch.clan_id)
                .ok()
                .flatten()
                .filter(|n| n.enabled && !n.notice.trim().is_empty())
                .map(|n| {
                    let clan_name = clan.as_ref().map(|c| c.name.as_str()).unwrap_or("");
                    let html = format!(
                        "<html><body><center><font color=\"LEVEL\">Clan Notice - {}</font></center><br>{}<br></body></html>",
                        super::npc_dialog::html_esc(clan_name),
                        super::npc_dialog::html_esc(n.notice.trim()),
                    );
                    encode_npc_html(0, &html)
                });
            (window, leader, notice_pkt)
        };

        let day_night_pkt = if is_night {
            encode_sunset()
        } else {
            encode_sunrise()
        };
        let henna_pkt = super::henna::build_henna_info_packet(
            &self.world_data,
            ch.class_id,
            &henna_symbols,
        );
        // Emit the observed login EtcStatusUpdate position with the Expertise
        // grade-penalty flag that matches the stats computed above. Residual
        // (Low, documented): the reference only sends EtcStatusUpdate at login
        // when the penalty/charge state is non-zero; native still emits the
        // all-zero frame at the observed login slot, which clients accept.
        let etc_status_pkt = encode_etc_status_update(
            0,
            weight_penalty,
            i32::from(all_block),
            0,
            i32::from(expertise_penalty > 0),
        );
        let welcome_pkt = encode_console_text(34, &[]);
        let party_delete_pkt = encode_party_small_window_delete_all();

        // C4 login order (reference EnterWorld): UserInfo, ItemsList, HennaInfo,
        // MacroList, EtcStatusUpdate, visible environment, skills + storage limits,
        // computed UserInfo, abnormal/short-buff state, party reset, sunrise/sunset,
        // clan window, final refresh block, shortcut bar, cooldowns, quest list,
        // final CharInfo/RelationChanged to others, welcome text.
        queue_send(&mut state.sessions, conn_id, &user_info_pre_pkt, outbound);
        queue_send(&mut state.sessions, conn_id, &items_pkt, outbound);
        queue_send(&mut state.sessions, conn_id, &henna_pkt, outbound);
        self.send_macro_list(state, conn_id, &macros, outbound);
        queue_send(&mut state.sessions, conn_id, &etc_status_pkt, outbound);
        // Emit already-hot bots around the entering player immediately instead
        // of waiting for the next living-world activation scan.
        let epoch_now = state.epoch_now_ms().max(0) as u64;
        super::bots::sync_visible_bots(
            &self.world_data,
            &self.store,
            state,
            epoch_now,
            self.opts.aoi_radius,
            outbound,
        );
        refresh_all_aoi(
            state,
            self.opts.aoi_radius,
            self.opts.show_monster_level,
            outbound,
        );
        queue_send(&mut state.sessions, conn_id, &skills_pkt, outbound);
        send_ex_storage_max_count(state, conn_id, outbound);
        queue_send(&mut state.sessions, conn_id, &user_info_post_pkt, outbound);
        if let Some(pkt) = abn_pkt.as_deref() {
            queue_send(&mut state.sessions, conn_id, pkt, outbound);
        }
        if let Some(pkt) = short_buff_pkt.as_deref() {
            queue_send(&mut state.sessions, conn_id, pkt, outbound);
        }
        queue_send(&mut state.sessions, conn_id, &party_delete_pkt, outbound);
        queue_send(&mut state.sessions, conn_id, &day_night_pkt, outbound);
        if let Some((info_pkt, member_list_pkt)) = clan_window {
            queue_send(&mut state.sessions, conn_id, &info_pkt, outbound);
            queue_send(&mut state.sessions, conn_id, &member_list_pkt, outbound);
        }
        if let Some(notice_pkt) = clan_notice_pkt {
            queue_send(&mut state.sessions, conn_id, &notice_pkt, outbound);
        }
        // Final refresh block after AoI/clan updates (EnterWorld.js:62-65).
        queue_send(&mut state.sessions, conn_id, &user_info_post_pkt, outbound);
        send_ex_storage_max_count(state, conn_id, outbound);
        if let Some(pkt) = abn_pkt.as_deref() {
            queue_send(&mut state.sessions, conn_id, pkt, outbound);
        }
        if let Some(pkt) = short_buff_pkt.as_deref() {
            queue_send(&mut state.sessions, conn_id, pkt, outbound);
        }
        queue_send(&mut state.sessions, conn_id, &shortcut_pkt, outbound);
        queue_send(&mut state.sessions, conn_id, &skill_cool_time_pkt, outbound);
        self.on_quest_list(state, conn_id, outbound);


        // Final self CharInfo + RelationChanged to other real players (EnterWorld.js:66-67).
        if let Some((_, char_info_pkt)) = live_char_info_for_session(state, conn_id) {
            let neighbors: Vec<i64> = state
                .sessions
                .get(&conn_id)
                .map(|s| s.known_actors.iter().copied().collect())
                .unwrap_or_default();
            for other_id in neighbors {
                if let Some(&other_conn) = state.char_to_conn.get(&other_id) {
                    queue_send(&mut state.sessions, other_conn, &char_info_pkt, outbound);
                }
            }
        }
        broadcast_relation_changed_for(

            state,
            conn_id,
            ch.clan_id,
            entering_clan_leader,
            outbound,
        );

        if is_dead {
            let (can_restart_castle, _, _) = super::siege::can_restart_at_castle(
                state,
                ch.clan_id,
                f64::from(ch.loc_x),
                f64::from(ch.loc_y),
                f64::from(ch.loc_z),
            );
            let die_pkt = encode_die(entity_id as i32, false, false, can_restart_castle, false);
            broadcast_to_player_and_viewers(state, conn_id, &die_pkt, outbound);
        } else {
            super::movement::sync_water_state(
                &self.world_data,
                state,
                conn_id,
                ch.loc_x,
                ch.loc_y,
                ch.loc_z,
                now_ms,
                outbound,
            );
            super::movement::sync_environmental_zones(
                &self.world_data,
                &self.store,
                state,
                conn_id,
                ch.loc_x,
                ch.loc_y,
                ch.loc_z,
                now_ms,
                outbound,
            );
        }
        super::vehicles::send_nearby_vehicles_on_enter(
            state,
            conn_id,
            ch.loc_x,
            ch.loc_y,
            outbound,
        );
        queue_send(&mut state.sessions, conn_id, &welcome_pkt, outbound);
        // Notify online friends that this character entered the world.
        super::interaction::notify_online_friends_presence(
            &self.store,
            state,
            conn_id,
            &ch.name,
            true,
            friend_ids,
            outbound,
        );
        if let Some(sky_pkt) = super::seven_signs::welcome_packet(&self.store, state) {
            queue_send(&mut state.sessions, conn_id, &sky_pkt, outbound);
        }
        if auto_class_master
            && !super::admin::eligible_auto_class_targets(&self.world_data, ch.class_id, ch.level)
                .is_empty()
        {
            super::admin::send_auto_class_master_dialog(&self.world_data, state, conn_id, outbound);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::AddItemSpec;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn reconnect_despawns_prior_session_before_reading_snapshot() {
        let dir = std::env::temp_dir().join(format!(
            "l2_enter_reconn_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let data_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let world_data = Arc::new(LoadedWorldData::load_from_dir(&data_dir).unwrap());
        let (mut store, _) = WorldStore::open(&dir.join("test.sqlite")).unwrap();
        store.ensure_account("headless_1", "pw").unwrap();
        store.ensure_account("headless_2", "pw").unwrap();
        let ch_init = store
            .create_character(crate::persistence::NewCharacterSpec {
                username: "headless_1".to_string(),
                name: "ReconnHero".to_string(),
                class_id: 0,
                race: 0,
                sex: 0,
                face: 0,
                hair: 0,
                hair_color: 0,
                level: 1,
                hp: 500.0,
                max_hp: 500.0,
                mp: 200.0,
                max_mp: 200.0,
                cp: 150.0,
                max_cp: 150.0,
                loc_x: 0,
                loc_y: 0,
                loc_z: 0,
                starter_items: vec![],
                starter_skills: vec![],
                starter_shortcuts: vec![],
            })
            .unwrap();
        let potion_id = store
            .add_item(
                ch_init.id,
                AddItemSpec {
                    self_id: 1060,
                    name: "Healing Potion".to_string(),
                    amount: 10,
                    enchant: 0,
                    slot: 0,
                    stackable: true,
                },
            )
            .unwrap()[0]
            .id;
        // Stage an unflushed WAL item mutation and stale DB vitals/location.
        store.record_item_amount(ch_init.id, potion_id, 3, false).unwrap();

        let store = Arc::new(Mutex::new(store));
        let wall_clock = WallClock::new();
        let start_ms = wall_clock.now_ms();
        let mut hot_world = HotWorldEngine::new(DEFAULT_SPATIAL_CELL_SIZE).unwrap();
        hot_world
            .upsert_entity(EntitySpec {
                entity_id: ch_init.id as u32,
                flags: FLAG_ALIVE | FLAG_REAL_PLAYER,
                hp: 123.0,
                max_hp: 500.0,
                mp: 21.5,
                max_mp: 38.4,
                cp: 33.0,
                max_cp: 50.56,
                hp_regen: 1.0,
                mp_regen: 1.0,
                cp_regen: 1.0,
                x: 82_100.0,
                y: 148_200.0,
                z: -3_450.0,
                move_speed: 115.0,
                aggro_radius: 0.0,
                aggro_eligible_at_ms: 0,
                lod_tier: 0,
            })
            .unwrap();
        let state = WorldState {
            sim: WorldSim::default(),
            sessions: HashMap::new(),
            char_to_conn: HashMap::new(),
            hot_world,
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
        let rt = GameRuntime {
            opts: GameServerOptions::default(),
            world_data: Arc::clone(&world_data),
            store: Arc::clone(&store),
            admissions: SessionAdmissionBook::new(),
            state: Mutex::new(state),
            tcp: Mutex::new(None),
            tick_stop: (Mutex::new(false), Condvar::new()),
            perf: Default::default(),
        };
        let mut st = rt.state.lock().unwrap();
        let (_, view) = build_user_info_and_view_with_stats(&ch_init, &world_data, 0, true);
        let mut s1 = ConnSession::new([0u8; 8]);
        s1.phase = ConnPhase::InWorld;
        s1.username = Some("headless_1".to_string());
        s1.selected_char_id = Some(ch_init.id);
        s1.actor = Some(view);
        st.sessions.insert(1, s1);
        st.char_to_conn.insert(ch_init.id, 1);

        // Negative control: unauthorized account cannot kick conn 1.
        let mut s3 = ConnSession::new([0u8; 8]);
        s3.phase = ConnPhase::Lobby;
        s3.username = Some("headless_2".to_string());
        s3.selected_char_id = Some(ch_init.id);
        st.sessions.insert(3, s3);
        let mut out = Vec::new();
        rt.on_enter_world(&mut st, 3, &mut out);
        assert_eq!(st.char_to_conn.get(&ch_init.id).copied(), Some(1));
        assert_eq!(st.sessions[&1].phase, ConnPhase::InWorld);

        // Positive control: legitimate reconnect on conn 2 flushes conn 1 first and reads fresh snapshot.
        let mut s2 = ConnSession::new([0u8; 8]);
        s2.phase = ConnPhase::Lobby;
        s2.username = Some("headless_1".to_string());
        s2.selected_char_id = Some(ch_init.id);
        st.sessions.insert(2, s2);
        out.clear();
        rt.on_enter_world(&mut st, 2, &mut out);
        assert_eq!(st.char_to_conn.get(&ch_init.id).copied(), Some(2));
        assert_eq!(st.sessions[&1].phase, ConnPhase::Lobby);
        let snap = st.hot_world.get_entity(ch_init.id as u32).unwrap();
        assert!((snap.hp - 123.0).abs() < 1e-3, "reconnect must load flushed HP, got {}", snap.hp);
        assert!((snap.mp - 21.5).abs() < 1e-3, "reconnect must load flushed MP, got {}", snap.mp);
        assert!((snap.cp - 33.0).abs() < 1e-3, "reconnect must load flushed CP, got {}", snap.cp);
        assert!((snap.x - 82_100.0).abs() < 1.0 && (snap.y - 148_200.0).abs() < 1.0);
        let db_check = rusqlite::Connection::open(dir.join("test.sqlite")).unwrap();
        let persisted_amt: i64 = db_check
            .query_row("SELECT amount FROM items WHERE id = ?1", [potion_id], |r| r.get(0))
            .unwrap();
        assert_eq!(persisted_amt, 3);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn make_rwv1_test_region(
        rx: u8,
        ry: u8,
        min_x: f32,
        min_y: f32,
        floor_raw_z: f32,
        water_min_raw_z: f32,
        water_max_raw_z: f32,
    ) -> Arc<geodata::L2g2Region> {
        let max_x = min_x + 32_768.0;
        let max_y = min_y + 32_768.0;
        let tris = [
            [[min_x, min_y, floor_raw_z], [max_x, min_y, floor_raw_z], [max_x, max_y, floor_raw_z]],
            [[min_x, min_y, floor_raw_z], [max_x, max_y, floor_raw_z], [min_x, max_y, floor_raw_z]],
        ];
        let mut rwv1 = Vec::new();
        rwv1.extend_from_slice(b"RWV1");
        rwv1.extend_from_slice(&[1u8, rx, ry, 0]);
        rwv1.extend_from_slice(&1u32.to_le_bytes());
        rwv1.extend_from_slice(&0u32.to_le_bytes());
        for v in [min_x, min_y, water_min_raw_z, max_x, max_y, water_max_raw_z] {
            rwv1.extend_from_slice(&v.to_le_bytes());
        }
        rwv1.extend_from_slice(&[0u8, 0, 0, 0]);
        rwv1.extend_from_slice(&water_max_raw_z.to_le_bytes());
        rwv1.extend_from_slice(&0.0f32.to_le_bytes());
        rwv1.extend_from_slice(&0.0f32.to_le_bytes());
        rwv1.extend_from_slice(&4u32.to_le_bytes());
        for [px, py] in [[min_x, min_y], [max_x, min_y], [max_x, max_y], [min_x, max_y]] {
            rwv1.extend_from_slice(&px.to_le_bytes());
            rwv1.extend_from_slice(&py.to_le_bytes());
        }
        let crc32 = |bytes: &[u8]| -> u32 {
            let mut crc = !0u32;
            for &b in bytes {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    crc = if (crc & 1) != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
                }
            }
            !crc
        };
        let mut bvh = Vec::new();
        bvh.extend_from_slice(&6u32.to_le_bytes());
        bvh.extend_from_slice(&2u32.to_le_bytes());
        bvh.extend_from_slice(&1u32.to_le_bytes());
        bvh.extend_from_slice(&(0x02u32 | 0x04u32).to_le_bytes());
        for v in [min_x, min_y, floor_raw_z, max_x, max_y, floor_raw_z] {
            bvh.extend_from_slice(&v.to_le_bytes());
        }
        bvh.extend_from_slice(&0.0f32.to_le_bytes());
        bvh.extend_from_slice(&0u32.to_le_bytes());
        for tri in tris {
            for p in tri {
                for c in p {
                    bvh.extend_from_slice(&c.to_le_bytes());
                }
            }
        }
        for i in 0..6u32 {
            bvh.extend_from_slice(&i.to_le_bytes());
        }
        for v in [min_x, min_y, floor_raw_z, max_x, max_y, floor_raw_z] {
            bvh.extend_from_slice(&v.to_le_bytes());
        }
        bvh.extend_from_slice(&0u32.to_le_bytes());
        bvh.extend_from_slice(&2u32.to_le_bytes());
        let mut nm = Vec::new();
        nm.extend_from_slice(b"RNM1");
        nm.extend_from_slice(&[1, rx, ry, 16, 2, 0]);
        nm.extend_from_slice(&20u16.to_le_bytes());
        nm.extend_from_slice(&46u16.to_le_bytes());
        nm.extend_from_slice(&1u16.to_le_bytes());
        nm.extend_from_slice(&4u32.to_le_bytes());
        nm.extend_from_slice(&1u32.to_le_bytes());
        nm.extend_from_slice(&4u32.to_le_bytes());
        nm.extend_from_slice(&0u32.to_le_bytes());
        nm.extend_from_slice(&1u32.to_le_bytes());
        nm.extend_from_slice(&1u32.to_le_bytes());
        nm.extend_from_slice(&1u32.to_le_bytes());
        nm.extend_from_slice(&0u32.to_le_bytes());
        nm.extend_from_slice(&1u32.to_le_bytes());
        let zq = floor_raw_z.round() as i16;
        for (px, py) in [(min_x, min_y), (max_x, min_y), (max_x, max_y), (min_x, max_y)] {
            let xc = ((px - min_x) / 16.0).round() as u16;
            let yc = ((py - min_y) / 16.0).round() as u16;
            nm.extend_from_slice(&xc.to_le_bytes());
            nm.extend_from_slice(&yc.to_le_bytes());
            nm.extend_from_slice(&zq.to_le_bytes());
        }
        nm.extend_from_slice(&0u32.to_le_bytes());
        nm.extend_from_slice(&4u32.to_le_bytes());
        for i in 0..4u32 {
            nm.extend_from_slice(&i.to_le_bytes());
        }
        for _ in 0..4u32 {
            nm.extend_from_slice(&u32::MAX.to_le_bytes());
        }
        nm.extend_from_slice(&[0u8, 0, 0, 0]);
        nm.extend_from_slice(&0u32.to_le_bytes());
        nm.extend_from_slice(&1u32.to_le_bytes());
        nm.extend_from_slice(&0u32.to_le_bytes());
        let sections = [
            (0x0002u16, 1u16, bvh),
            (0x0003u16, 1u16, nm),
            (0x0004u16, 0u16, rwv1),
        ];
        let dir_end = 64 + sections.len() * 24;
        let mut cursor = dir_end;
        let mut entries = Vec::new();
        for (kind, flags, payload) in &sections {
            let off = (cursor + 7) & !7;
            entries.push((*kind, *flags, crc32(payload), off as u64, payload.len() as u32));
            cursor = off + payload.len();
        }
        let mut reg_bytes = vec![0u8; cursor];
        for (e, (_, _, payload)) in entries.iter().zip(sections.iter()) {
            let s = e.3 as usize;
            reg_bytes[s..s + payload.len()].copy_from_slice(payload);
        }
        let payload_crc = crc32(&reg_bytes[dir_end..]);
        for (i, e) in entries.iter().enumerate() {
            let p = 64 + i * 24;
            reg_bytes[p..p + 2].copy_from_slice(&e.0.to_le_bytes());
            reg_bytes[p + 2..p + 4].copy_from_slice(&e.1.to_le_bytes());
            reg_bytes[p + 4..p + 8].copy_from_slice(&e.2.to_le_bytes());
            reg_bytes[p + 8..p + 16].copy_from_slice(&e.3.to_le_bytes());
            reg_bytes[p + 16..p + 20].copy_from_slice(&e.4.to_le_bytes());
            reg_bytes[p + 20..p + 24].copy_from_slice(&e.4.to_le_bytes());
        }
        reg_bytes[0..4].copy_from_slice(b"L2G2");
        reg_bytes[4..6].copy_from_slice(&1u16.to_le_bytes());
        reg_bytes[10] = rx;
        reg_bytes[11] = ry;
        reg_bytes[14] = 16;
        reg_bytes[15] = 2;
        reg_bytes[16..18].copy_from_slice(&4500u16.to_le_bytes());
        reg_bytes[18..20].copy_from_slice(&46u16.to_le_bytes());
        reg_bytes[20..22].copy_from_slice(&(entries.len() as u16).to_le_bytes());
        reg_bytes[28..32].copy_from_slice(&payload_crc.to_le_bytes());
        let total_len = reg_bytes.len() as u64;
        reg_bytes[32..40].copy_from_slice(&total_len.to_le_bytes());
        reg_bytes[40..44].copy_from_slice(&(min_x as i32).to_le_bytes());
        reg_bytes[44..48].copy_from_slice(&(min_y as i32).to_le_bytes());
        reg_bytes[48..52].copy_from_slice(&(floor_raw_z as i32).to_le_bytes());
        reg_bytes[52..56].copy_from_slice(&1u32.to_le_bytes());
        let hcrc = crc32(&reg_bytes[0..64]);
        reg_bytes[24..28].copy_from_slice(&hcrc.to_le_bytes());
        Arc::new(geodata::L2g2Region::from_bytes(&reg_bytes).expect("decode test rwv1 l2g2"))
    }

    fn make_enter_world_water_runtime(
        label: &str,
        water_zones: Vec<l2_world_data::zones::WaterZone>,
    ) -> (super::super::tests::TempDirGuard, GameRuntime) {
        let mut wd = LoadedWorldData::minimal_builtin();
        wd.water_zones = water_zones;
        let world_data = Arc::new(wd);
        let temp = super::super::tests::TempDirGuard::new(label);
        let (mut store, _) = WorldStore::open(&temp.path.join("world.sqlite")).unwrap();
        store.set_world_data(Arc::clone(&world_data));
        let store = Arc::new(Mutex::new(store));
        let wall_clock = WallClock::new();
        let start_ms = wall_clock.now_ms();
        let state = WorldState {
            sim: WorldSim::default(),
            sessions: HashMap::new(),
            char_to_conn: HashMap::new(),
            hot_world: HotWorldEngine::new(DEFAULT_SPATIAL_CELL_SIZE).unwrap(),
            aoi_grid: SpatialGrid2D::new(DEFAULT_SPATIAL_CELL_SIZE).unwrap(),
            npc_world: NpcWorld::new(start_ms),
            ground_items: GroundItemWorld::new(),
            geodata: geodata::NativeGeodata::new_with_format(
                std::path::PathBuf::new(),
                geodata::GeodataFormat::L2g2,
            ),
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
        let rt = GameRuntime {
            opts: GameServerOptions::default(),
            world_data,
            store,
            admissions: SessionAdmissionBook::new(),
            state: Mutex::new(state),
            tcp: Mutex::new(None),
            tick_stop: (Mutex::new(false), Condvar::new()),
            perf: Default::default(),
        };
        (temp, rt)
    }

    fn enter_world_char_at(
        rt: &GameRuntime,
        state: &mut WorldState,
        conn_id: u64,
        account: &str,
        name: &str,
        x: i32,
        y: i32,
        z: i32,
    ) -> (i64, Vec<Vec<u8>>) {
        let ch = {
            let mut st = rt.store.lock().unwrap();
            st.ensure_account(account, "pw").unwrap();
            st.create_character(crate::persistence::NewCharacterSpec {
                username: account.to_string(),
                name: name.to_string(),
                class_id: 0,
                race: 0,
                sex: 0,
                face: 0,
                hair: 0,
                hair_color: 0,
                level: 10,
                hp: 500.0,
                max_hp: 500.0,
                mp: 200.0,
                max_mp: 200.0,
                cp: 100.0,
                max_cp: 100.0,
                loc_x: x,
                loc_y: y,
                loc_z: z,
                starter_items: vec![],
                starter_skills: vec![],
                starter_shortcuts: vec![],
            })
            .unwrap()
        };
        let mut sess = ConnSession::new([0u8; 8]);
        sess.phase = ConnPhase::Lobby;
        sess.username = Some(account.to_string());
        sess.selected_char_id = Some(ch.id);
        state.sessions.insert(conn_id, sess);
        let mut out = Vec::new();
        rt.on_enter_world(state, conn_id, &mut out);
        let pkts = out
            .into_iter()
            .filter_map(|cmd| match cmd {
                OutboundCmd::Send(cid, frame) if cid == conn_id => {
                    unframe_body(&frame).ok().map(|b| b.to_vec())
                }
                _ => None,
            })
            .collect();
        (ch.id, pkts)
    }

    #[test]
    fn enter_world_prefers_rwv1_over_raw_water_zones_and_falls_back_on_l2j() {
        // Region (17, 25): Magic Shop courtyard dry floor raw -3756 (server -3730),
        // RWV1 water raw [-4780, -3780] (server [-4754, -3754]).
        // Region (20, 18): deep RWV1 sea seabed raw -4682 (server -4656), water server [-4754, -3754].
        // Region (18, 25): non-RWV1 `.l2j` sea fallback seabed -4656, water_zone [-4780, -3780].
        // Deliberately add an unshifted raw WaterZone over (17, 25) covering up to -3700.
        let water_zones = vec![
            l2_world_data::zones::WaterZone {
                id: 1,
                shape: l2_world_data::zones::WaterZoneShape::Cuboid,
                min_x: -98_304,
                max_x: -65_536,
                min_y: 229_376,
                max_y: 262_144,
                min_z: -4_780,
                max_z: -3_700,
            },
            l2_world_data::zones::WaterZone {
                id: 2,
                shape: l2_world_data::zones::WaterZoneShape::Cuboid,
                min_x: -65_536,
                max_x: -32_768,
                min_y: 229_376,
                max_y: 262_144,
                min_z: -4_780,
                max_z: -3_780,
            },
        ];
        let (_temp, rt) = make_enter_world_water_runtime("enter_rwv1_water", water_zones);
        let mut st = rt.state.lock().unwrap();
        st.geodata.register_test_l2g2_region(
            17,
            25,
            make_rwv1_test_region(17, 25, -98_304.0, 229_376.0, -3_756.0, -4_780.0, -3_780.0),
        );
        st.geodata.register_test_l2g2_region(
            20,
            18,
            make_rwv1_test_region(20, 18, 0.0, 0.0, -4_682.0, -4_780.0, -3_780.0),
        );
        let l2j_zb = (-4_656i16).to_le_bytes();
        st.geodata
            .register_test_region(18, 25, vec![0i32; 65_536], vec![0u8, l2j_zb[0], l2j_zb[1]])
            .unwrap();

        // 1. RWV1 dry overrides unshifted raw WaterZone (max_z=-3700): z=-3710 must snap to -3730.
        assert_eq!(st.geodata.floor_z(-84_600, 240_937, -3_710), Some(-3_730));
        let (dry_id, dry_pkts) = enter_world_char_at(
            &rt,
            &mut st,
            1,
            "ew_dry_override",
            "EwDryOver",
            -84_600,
            240_937,
            -3_710,
        );
        let dry_z = st.hot_world.get_entity(dry_id as u32).unwrap().z;
        assert!(
            (dry_z - (-3_730.0)).abs() <= 1.0,
            "RWV1 dry floor must override raw c4_water_zones and snap -3710 to -3730, got {dry_z}"
        );
        assert!(!st.sessions[&1].in_water);
        assert_eq!(st.sessions[&1].liquid_status, l2_geodata_core::LiquidStatus::Dry);
        assert!(!dry_pkts.iter().any(|p| p.first() == Some(&0x6d)));

        // 2. Saved raw client Z (-3755) on dry Magic Shop floor (-3730) snaps to -3730 with no breath gauge.
        let (raw_id, raw_pkts) = enter_world_char_at(
            &rt,
            &mut st,
            2,
            "ew_raw_z",
            "EwRawZ",
            -84_600,
            240_937,
            -3_755,
        );
        let raw_z = st.hot_world.get_entity(raw_id as u32).unwrap().z;
        assert!(
            (raw_z - (-3_730.0)).abs() <= 1.0,
            "raw client Z -3755 on dry Magic Shop floor must snap to -3730, got {raw_z}"
        );
        assert!(!st.sessions[&2].in_water);
        assert_eq!(st.sessions[&2].liquid_status, l2_geodata_core::LiquidStatus::Dry);
        assert!(!raw_pkts.iter().any(|p| p.first() == Some(&0x6d)));

        // 3a. Real RWV1 deep water at surface (-3800, eyes >= -3754) stays swimming without breath gauge.
        let (wet_surf_id, wet_surf_pkts) = enter_world_char_at(
            &rt,
            &mut st,
            3,
            "ew_rwv1_surf",
            "EwRwv1Surf",
            500,
            500,
            -3_800,
        );
        let wet_surf_z = st.hot_world.get_entity(wet_surf_id as u32).unwrap().z;
        assert!(
            (wet_surf_z - (-3_800.0)).abs() <= 1.0,
            "RWV1 surface swimmer must stay at -3800, got {wet_surf_z}"
        );
        assert!(st.sessions[&3].in_water);
        assert_eq!(
            st.sessions[&3].liquid_status,
            l2_geodata_core::LiquidStatus::SurfaceSwim
        );
        assert!(!wet_surf_pkts.iter().any(|p| p.first() == Some(&0x6d)));

        // 3b. Deep RWV1 water (eyes < -3754) is Submerged and emits breath gauge.
        let (wet_sub_id, wet_sub_pkts) = enter_world_char_at(
            &rt,
            &mut st,
            4,
            "ew_rwv1_sub",
            "EwRwv1Sub",
            500,
            500,
            -3_850,
        );
        let wet_sub_z = st.hot_world.get_entity(wet_sub_id as u32).unwrap().z;
        assert!(
            (wet_sub_z - (-3_850.0)).abs() <= 1.0,
            "RWV1 submerged swimmer must stay at -3850, got {wet_sub_z}"
        );
        assert!(st.sessions[&4].in_water);
        assert_eq!(
            st.sessions[&4].liquid_status,
            l2_geodata_core::LiquidStatus::Submerged
        );
        assert!(wet_sub_pkts.iter().any(|p| p.first() == Some(&0x6d)));

        // 4a. Non-RWV1 `.l2j` region at surface (-3800, eyes >= -3780) is SurfaceSwim without breath gauge.
        let (l2j_surf_id, l2j_surf_pkts) = enter_world_char_at(
            &rt,
            &mut st,
            5,
            "ew_l2j_surf",
            "EwL2jSurf",
            -50_000,
            240_000,
            -3_800,
        );
        let l2j_surf_z = st.hot_world.get_entity(l2j_surf_id as u32).unwrap().z;
        assert!(
            (l2j_surf_z - (-3_800.0)).abs() <= 1.0,
            ".l2j fallback surface swimmer must stay at -3800, got {l2j_surf_z}"
        );
        assert!(st.sessions[&5].in_water);
        assert_eq!(
            st.sessions[&5].liquid_status,
            l2_geodata_core::LiquidStatus::SurfaceSwim
        );
        assert!(!l2j_surf_pkts.iter().any(|p| p.first() == Some(&0x6d)));

        // 4b. Non-RWV1 `.l2j` region deep underwater (-3850, eyes < -3780) is Submerged with breath gauge.
        let (l2j_sub_id, l2j_sub_pkts) = enter_world_char_at(
            &rt,
            &mut st,
            6,
            "ew_l2j_sub",
            "EwL2jSub",
            -50_000,
            240_000,
            -3_850,
        );
        let l2j_sub_z = st.hot_world.get_entity(l2j_sub_id as u32).unwrap().z;
        assert!(
            (l2j_sub_z - (-3_850.0)).abs() <= 1.0,
            ".l2j fallback submerged swimmer must stay at -3850, got {l2j_sub_z}"
        );
        assert!(st.sessions[&6].in_water);
        assert_eq!(
            st.sessions[&6].liquid_status,
            l2_geodata_core::LiquidStatus::Submerged
        );
        assert!(l2j_sub_pkts.iter().any(|p| p.first() == Some(&0x6d)));

        // 5. Mid-air logout above RWV1 dry Magic Shop ground snaps honestly down via ground_z_raycast.
        let (air_dry_id, air_dry_pkts) = enter_world_char_at(
            &rt,
            &mut st,
            7,
            "ew_midair_dry",
            "EwMidairDry",
            -84_600,
            240_937,
            -2_500,
        );
        let air_dry_z = st.hot_world.get_entity(air_dry_id as u32).unwrap().z;
        assert!(
            (air_dry_z - (-3_730.0)).abs() <= 1.0,
            "mid-air relog over dry floor must land at -3730 via ground_z_raycast, got {air_dry_z}"
        );
        assert_eq!(st.sessions[&7].liquid_status, l2_geodata_core::LiquidStatus::Dry);
        assert!(!air_dry_pkts.iter().any(|p| p.first() == Some(&0x6d)));

        // 6. Mid-air logout over RWV1 sea lands on water surface (-3754), never on seabed (-4656).
        let (air_sea_id, _) = enter_world_char_at(
            &rt,
            &mut st,
            8,
            "ew_midair_sea",
            "EwMidairSea",
            500,
            500,
            -2_500,
        );
        let air_sea_z = st.hot_world.get_entity(air_sea_id as u32).unwrap().z;
        assert!(
            (air_sea_z - (-3_754.0)).abs() <= 1.0,
            "mid-air relog over RWV1 sea must clamp to water surface -3754, got {air_sea_z}"
        );
        assert!(st.sessions[&8].in_water);
        assert_eq!(
            st.sessions[&8].liquid_status,
            l2_geodata_core::LiquidStatus::SurfaceSwim
        );
    }
}
