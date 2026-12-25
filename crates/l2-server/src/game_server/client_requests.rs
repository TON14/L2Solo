//! Wired simple C4 client requests and explicit guards for request families whose
//! domain features are not implemented in the native server yet.
//!
//! Implemented client-visible handlers:
//! - `Appeared` (0x30): resend computed `UserInfo` + viewer `CharInfo`
//! - `ChangeWaitType` (0x1d): sit / stand with `ChangeWaitType` broadcast
//! - `SocialAction` (0x1b): social/emote broadcast
//! - `TrashItem` (0x59): inventory delete + `ItemsList`/equipment refresh
//! - `ExtendedAutoSoulShot` (0xd0/5): auto-shot toggle state + `ExAutoSoulShot`
//! - `UserCommand` (0xaa): clan-war list commands answer with the C4 system text
//! - `ShowMap` (0xcd): `ShowMap` (0x9d) response
//!
//! Explicit guards: every remaining decoded variant whose full feature is still
//! outside the native domain answers `ActionFailed` (`0x25`) or is a documented
//! no-op, so no client request silently falls through the dispatcher.

use l2_c4_protocol::game_responses::{
    encode_action_failed, encode_auto_soul_shot, encode_console_text, encode_show_map,
    encode_social_action, encode_speak, encode_walk_and_run, ConsoleParam,
};
use l2_hot_world_core::{FLAG_ALIVE, FLAG_MOVING};
use l2_hot_combat_core::shots::{self as shot_rules, ShotKind};

use crate::persistence::{ConsumeItemOutcome, RecommendError};

use super::items::refresh_actor_equipment_and_stats;
use super::skills_list::{armor_set_skill_ids_for_items, build_skills_list_packet};
use super::*;

const SHOW_MAP_ID: i32 = 1665;
const CHAT_SYSTEM: i32 = 10;
const SOCIAL_ACTION_MIN_PLAYER_ID: i32 = 2;
const SOCIAL_ACTION_MAX_PLAYER_ID: i32 = 14;
const SYSMSG_INVALID_TARGET: i32 = 144;
const SYSMSG_REC_SELF: i32 = 829;
const SYSMSG_REC_GIVEN: i32 = 830;
const SYSMSG_REC_RECEIVED: i32 = 831;
const SYSMSG_REC_DUPLICATE: i32 = 832;
const SYSMSG_REC_EXHAUSTED: i32 = 833;
const SYSMSG_REC_LEVEL: i32 = 898;
const SYSMSG_REC_TARGET_FULL: i32 = 1188;

fn actor_in_world(state: &WorldState, conn_id: u64) -> Option<(i64, String)> {
    let session = state
        .sessions
        .get(&conn_id)
        .filter(|s| s.phase == ConnPhase::InWorld)?;
    let actor = session.actor.as_ref()?;
    Some((actor.char_id, actor.name.clone()))
}

fn actor_alive_and_moving(state: &WorldState, char_id: i64) -> Option<(bool, bool)> {
    let snap = state.hot_world.get_entity(char_id as u32)?;
    Some((
        (snap.flags & FLAG_ALIVE) != 0,
        (snap.flags & FLAG_MOVING) != 0,
    ))
}

fn actor_is_busy_for_posture(state: &WorldState, conn_id: u64, char_id: i64) -> bool {
    let now_ms = state.wall_clock.now_ms();
    let (_, moving) = actor_alive_and_moving(state, char_id).unwrap_or((false, false));
    let session_busy = state.sessions.get(&conn_id).is_some_and(|s| {
        s.combat.active_cast.is_some()
            || s.combat.swing_end_ms > now_ms
            || s.skill_approach.is_some()
    });
    moving || session_busy
}

/// Sends `ActionFailed` only to an in-world session (matching JS guards that return
/// silently before the actor exists).
fn send_action_failed_in_world(state: &mut WorldState, conn_id: u64, outbound: &mut Vec<OutboundCmd>) {
    if state
        .sessions
        .get(&conn_id)
        .is_some_and(|s| s.phase == ConnPhase::InWorld && s.actor.is_some())
    {
        let fail = encode_action_failed();
        queue_send(&mut state.sessions, conn_id, &fail, outbound);
    }
}

/// Sends the self load `StatusUpdate` (`0x0e`) JS `Backpack.deleteItem` emits after
/// `ItemsList` via `syncActorLoad` for non-equipped removals.
pub(super) fn send_self_load_status_update(
    state: &mut WorldState,
    conn_id: u64,
    outbound: &mut Vec<OutboundCmd>,
) {
    let pkt = state.sessions.get(&conn_id).and_then(|session| {
        let actor = session.actor.as_ref()?;
        let snap = state.hot_world.get_entity(actor.char_id as u32)?;
        Some(build_self_vitals_and_load_status_update(
            actor.char_id as i32,
            f64::from(snap.hp),
            f64::from(snap.max_hp),
            f64::from(snap.mp),
            f64::from(snap.max_mp),
            f64::from(snap.cp),
            f64::from(snap.max_cp),
            actor.cur_load,
            actor.max_load,
        ))
    });
    if let Some(pkt) = pkt {
        queue_send(&mut state.sessions, conn_id, &pkt, outbound);
    }
}

enum TrashOutcome {
    Done {
        outcome: ConsumeItemOutcome,
        before_armor_set_ids: Vec<i32>,
        after_items: Vec<crate::persistence::ItemRecord>,
        learned_skills: Vec<(i32, i32, bool)>,
    },
    Failed,
}

impl GameRuntime {
    /// Handles `ActionUse` (`0x45`): C4 basic-action ids (0x00 sit/stand toggle,
    /// 0x01 walk/run toggle), documented guards for pet/mount/manufacture/recommend
    /// actions, and the summon control actions in `summon::on_action_use`.
    pub(super) fn on_action_use_request(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        action_id: i32,
        ctrl: bool,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        // JS `actor.isDead()` emits `ActionFailed` before `BasicAction` returns,
        // so every dead-actor basic action answers `ActionFailed`.
        let Some((char_id, _)) = actor_in_world(state, conn_id) else {
            return;
        };
        if !actor_alive_and_moving(state, char_id).is_some_and(|(alive, _)| alive) {
            let fail = encode_action_failed();
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return;
        }
        // BasicAction.js rejects when `EffectRestrictions.canUseBasicAction` is
        // false (control impairments or Fake Death).
        let now_ms = state.wall_clock.now_ms();
        if state
            .sessions
            .get(&conn_id)
            .is_some_and(|s| super::effects::basic_action_blocked(s, now_ms))
        {
            let fail = encode_action_failed();
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return;
        }
        match action_id {
            0x00 => self.on_basic_sit_stand(state, conn_id, outbound),
            0x01 => self.on_basic_walk_run(state, conn_id, outbound),
            0x13 => {
                // Pet unsummon to control item: native summons have no control item.
                send_action_failed_in_world(state, conn_id, outbound);
            }
            0x26 => {
                // Strider mount/dismount: no native mount state yet.
                send_action_failed_in_world(state, conn_id, outbound);
            }
            0x25 => {
                // Dwarven manufacture opens RecipeShopManageList in dwarven mode.
                self.on_recipe_shop_manage_list(state, conn_id, Some(true), outbound);
            }
            0x33 => {
                // General/common manufacture opens RecipeShopManageList in common mode.
                self.on_recipe_shop_manage_list(state, conn_id, Some(false), outbound);
            }
            0x28 => {
                // Recommend currently selected target (falls back to ActionFailed when none selected).
                let target_id = state
                    .sessions
                    .get(&conn_id)
                    .and_then(|s| s.target_id)
                    .unwrap_or(0);
                self.on_recommend(state, conn_id, target_id, outbound);
            }
            _ => super::summon::on_action_use_with_store(
                &self.world_data,
                state,
                conn_id,
                action_id,
                ctrl,
                Some(&self.store),
                outbound,
            ),
        }
    }

    /// ActionUse 0x00: toggle sit/stand like JS `BasicAction.sitAndStand`.
    fn on_basic_sit_stand(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        let Some((char_id, seated_now)) = state
            .sessions
            .get(&conn_id)
            .filter(|s| s.phase == ConnPhase::InWorld)
            .and_then(|session| {
                let actor = session.actor.as_ref()?;
                Some((actor.char_id, actor.seated))
            })
        else {
            return;
        };
        let Some((alive, moving)) = actor_alive_and_moving(state, char_id) else {
            return;
        };
        if !alive {
            let fail = encode_action_failed();
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return;
        }
        if moving || actor_is_busy_for_posture(state, conn_id, char_id) {
            // Reference queues the posture request while hits/casts/motion play;
            // the native hot world rejects it cleanly instead of mutating mid-action.
            let fail = encode_action_failed();
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return;
        }
        if super::private_store::set_posture(state, conn_id, !seated_now, outbound) {
            // Seated/standing passives (148, 1297) and the hot-world regen state
            // multiplier change with posture; rebuild the actor stats/UserInfo.
            let _ = refresh_actor_equipment_and_stats(
                &self.world_data,
                &self.store,
                state,
                conn_id,
                true,
                true,
                false,
                outbound,
            );
        }
    }

    /// ActionUse 0x01: toggle walk/run, broadcast `WalkAndRun` (0x2e) to self and
    /// viewers, then refresh self `UserInfo` and viewer `CharInfo`.
    fn on_basic_walk_run(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        let Some((char_id, _)) = actor_in_world(state, conn_id) else {
            return;
        };
        let Some((alive, _)) = actor_alive_and_moving(state, char_id) else {
            return;
        };
        if !alive {
            let fail = encode_action_failed();
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return;
        }
        let walking = match state.sessions.get_mut(&conn_id) {
            Some(session) => {
                session.walking = !session.walking;
                session.walking
            }
            None => return,
        };
        // C4 WalkAndRun movement: 0 = walking, 1 = running (sent after the toggle).
        let walk_pkt = encode_walk_and_run(char_id as i32, i32::from(!walking));
        broadcast_to_player_and_viewers(state, conn_id, &walk_pkt, outbound);
        let refreshed = refresh_actor_equipment_and_stats(
            &self.world_data,
            &self.store,
            state,
            conn_id,
            true,
            true,
            false,
            outbound,
        );
        // A buff refresh already updates a mid-leg destination speed; the
        // WalkAndRun toggle must do the same so the active leg continues at
        // the newly selected gait's collective speed without resetting its path.
        if let Some((_, view)) = refreshed {
            if let Some(snap) = state.hot_world.get_entity(char_id as u32) {
                if (snap.flags & FLAG_MOVING) != 0 {
                    let active_speed = if walking {
                        view.walk_speed
                    } else {
                        view.run_speed
                    };
                    let _ = state.hot_world.set_destination(
                        char_id as u32,
                        snap.dest_x,
                        snap.dest_y,
                        snap.dest_z,
                        active_speed as f32,
                    );
                }
            }
        }
    }

    /// Handles `Appeared` (`0x30`): recomputes the local actor and broadcasts the
    /// viewer-visible `CharInfo` (`UserInfo` to self, `CharInfo` to known actors).
    pub(super) fn on_appeared(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        let in_world = state
            .sessions
            .get(&conn_id)
            .is_some_and(|s| s.phase == ConnPhase::InWorld && s.actor.is_some());
        if !in_world {
            return;
        }
        let _ = refresh_actor_equipment_and_stats(
            &self.world_data,
            &self.store,
            state,
            conn_id,
            true,
            true,
            false,
            outbound,
        );
    }

    /// Handles `SocialAction` (`0x1b`): validates player emote ID (`2..=14`) and
    /// posture/store/fishing restrictions, then broadcasts `SocialAction` (`0x2d`)
    /// to the actor and its viewers. Dead, moving or mid-action actors silently ignore it.
    pub(super) fn on_social_action(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        action_id: i32,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        let Some((char_id, _)) = actor_in_world(state, conn_id) else {
            return;
        };
        if !(SOCIAL_ACTION_MIN_PLAYER_ID..=SOCIAL_ACTION_MAX_PLAYER_ID).contains(&action_id) {
            let fail = encode_action_failed();
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return;
        }
        // SocialAction.js rejects control-impaired, fake-dead, seated, store, and fishing actors.
        let now_ms = state.wall_clock.now_ms();
        let posture_or_effect_blocked = state.sessions.get(&conn_id).is_some_and(|s| {
            super::effects::basic_action_blocked(s, now_ms)
                || s.fishing.is_some()
                || s.actor
                    .as_ref()
                    .is_some_and(|a| a.seated || a.private_store_type != 0)
        });
        if posture_or_effect_blocked {
            let fail = encode_action_failed();
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return;
        }
        let Some((alive, moving)) = actor_alive_and_moving(state, char_id) else {
            return;
        };
        if !alive || moving || actor_is_busy_for_posture(state, conn_id, char_id) {
            return;
        }
        let pkt = encode_social_action(char_id as i32, action_id);
        broadcast_to_player_and_viewers(state, conn_id, &pkt, outbound);
    }

    /// Handles `ChangeWaitType` (`0x1d`): C4 wait type 0 = sit, 1 = stand.
    /// Rejects already-matching posture and busy actors with `ActionFailed`.
    pub(super) fn on_change_wait_type(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        wait_type: i32,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        if wait_type != 0 && wait_type != 1 {
            return;
        }
        let Some((char_id, seated_now)) = state
            .sessions
            .get(&conn_id)
            .filter(|s| s.phase == ConnPhase::InWorld)
            .and_then(|session| {
                let actor = session.actor.as_ref()?;
                Some((actor.char_id, actor.seated))
            })
        else {
            return;
        };
        let Some((alive, moving)) = actor_alive_and_moving(state, char_id) else {
            return;
        };
        if !alive {
            return;
        }
        // ChangeWaitType is the explicit sit/stand request; reject it under the
        // same BasicAction impairment / Fake Death gate.
        let now_ms = state.wall_clock.now_ms();
        if state
            .sessions
            .get(&conn_id)
            .is_some_and(|s| super::effects::basic_action_blocked(s, now_ms))
        {
            let fail = encode_action_failed();
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return;
        }
        let target_seated = wait_type == 0;
        if target_seated == seated_now {
            let fail = encode_action_failed();
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return;
        }
        if moving || actor_is_busy_for_posture(state, conn_id, char_id) {
            // The reference server queues sit/stand while a cast, swing or movement
            // plays; the native hot world does not implement that queue yet, so it
            // rejects cleanly instead of mutating posture mid-action.
            let fail = encode_action_failed();
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return;
        }
        if super::private_store::set_posture(state, conn_id, target_seated, outbound) {
            let _ = refresh_actor_equipment_and_stats(
                &self.world_data,
                &self.store,
                state,
                conn_id,
                true,
                true,
                false,
                outbound,
            );
        }
    }

    /// Handles `StartRotating` (`0x4a`): the reference server ignores rotation start
    /// requests (no server-side rotation state), so this is an explicit no-op.
    pub(super) fn on_start_rotating(&self) {}

    /// Handles `FinishRotating` (`0x4b`): explicit no-op matching the reference server.
    pub(super) fn on_finish_rotating(&self) {}

    /// Handles `ShowMap` (`0xcd`): replies `ShowMap` (`0x9d`) with the C4 map id.
    pub(super) fn on_show_map(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        if actor_in_world(state, conn_id).is_none() {
            return;
        }
        let pkt = encode_show_map(SHOW_MAP_ID);
        queue_send(&mut state.sessions, conn_id, &pkt, outbound);
    }

    /// Handles `TrashItem` (`0x59`): deletes `count` units from item `id`, refreshes
    /// stats/equipment when a worn item disappears, and always refreshes `ItemsList`.
    pub(super) fn on_trash_item(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        id: i32,
        count: i32,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        let fail = encode_action_failed();
        let Some((char_id, is_alive, blocked)) = state
            .sessions
            .get(&conn_id)
            .filter(|s| s.phase == ConnPhase::InWorld)
            .and_then(|session| {
                let actor = session.actor.as_ref()?;
                let snap = state.hot_world.get_entity(actor.char_id as u32)?;
                let blocked = actor.private_store_type != 0
                    || session.active_enchant_item.is_some()
                    || session.active_merchant_trade.is_some();
                Some((actor.char_id, (snap.flags & FLAG_ALIVE) != 0, blocked))
            })
        else {
            return;
        };
        if !is_alive || blocked || count < 1 || id <= 0 {
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return;
        }

        let item_id = i64::from(id);
        let outcome = {
            let Ok(mut store) = self.store.lock() else {
                return;
            };
            if let Some(character) = store.character_by_id(char_id) {
                let before_armor_set_ids = armor_set_skill_ids_for_items(&character.items);
                match character.items.iter().find(|it| it.id == item_id && it.amount > 0) {
                    None => TrashOutcome::Failed,
                    Some(item) => {
                        if super::olympiad::is_hero_weapon_indestructible(item.self_id) {
                            TrashOutcome::Failed
                        } else {
                            let stackable = self
                                .world_data
                                .item_wire
                                .get(&item.self_id)
                                .is_some_and(|wire| wire.stackable);
                            match store.consume_item(char_id, item_id, i64::from(count), stackable) {
                                Ok(consume_outcome) => {
                                    let after_items = store
                                        .character_by_id(char_id)
                                        .map(|ch| ch.items)
                                        .unwrap_or_default();
                                    let learned_skills = store.skills_for_character(char_id);
                                    TrashOutcome::Done {
                                        outcome: consume_outcome,
                                        before_armor_set_ids,
                                        after_items,
                                        learned_skills,
                                    }
                                }
                                Err(_) => TrashOutcome::Failed,
                            }
                        }
                    }
                }
            } else {
                TrashOutcome::Failed
            }
        };
        let TrashOutcome::Done {
            outcome,
            before_armor_set_ids,
            after_items,
            learned_skills,
        } = outcome
        else {
            queue_send(&mut state.sessions, conn_id, &fail, outbound);
            return;
        };

        match outcome {
            ConsumeItemOutcome::Deleted { was_equipped, .. } => {
                if was_equipped {
                    let after_armor_set_ids = armor_set_skill_ids_for_items(&after_items);
                    if after_armor_set_ids != before_armor_set_ids {
                        let skills_pkt =
                            build_skills_list_packet(&learned_skills, &after_armor_set_ids);
                        queue_send(&mut state.sessions, conn_id, &skills_pkt, outbound);
                    }
                }
                let _ = refresh_actor_equipment_and_stats(
                    &self.world_data,
                    &self.store,
                    state,
                    conn_id,
                    was_equipped,
                    was_equipped,
                    true,
                    outbound,
                );
                if !was_equipped {
                    // JS deleteItem: ItemsList then syncActorLoad -> StatusUpdate.
                    send_self_load_status_update(state, conn_id, outbound);
                }
            }
            ConsumeItemOutcome::Updated(_) => {
                let _ = refresh_actor_equipment_and_stats(
                    &self.world_data,
                    &self.store,
                    state,
                    conn_id,
                    false,
                    false,
                    true,
                    outbound,
                );
                send_self_load_status_update(state, conn_id, outbound);
            }
        }
    }

    /// Handles `ExtendedAutoSoulShot` (`0xd0` sub-opcode 5): toggles auto-shot state
    /// for an owned soulshot/spiritshot compatible with the equipped weapon's grade.
    ///
    /// Enabling also performs the JS `chargeFirstShot`: when the matching loaded flag
    /// is clear it consumes the weapon per-action count, sets the loaded flag and
    /// broadcasts the shot item's 0x48 charge animation. Disabling only removes the
    /// auto flag and never unloads an already-loaded shot.
    pub(super) fn on_auto_soul_shot(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        item_id: i32,
        enabled: i32,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        let Some((char_id, alive, weapon_rank)) = state
            .sessions
            .get(&conn_id)
            .filter(|s| s.phase == ConnPhase::InWorld)
            .and_then(|session| {
                let actor = session.actor.as_ref()?;
                let snap = state.hot_world.get_entity(actor.char_id as u32)?;
                let rank = super::shots::actor_weapon_rank(&self.world_data, actor);
                Some((actor.char_id, (snap.flags & FLAG_ALIVE) != 0, rank))
            })
        else {
            return;
        };
        if !alive || (enabled != 0 && enabled != 1) || item_id <= 0 {
            return;
        }
        let is_beast_shot = ShotKind::from_beast_item_id(item_id).is_some();
        if is_beast_shot {
            if enabled == 1 && state.npc_world.active_summon_for_owner(char_id).is_none() {
                return;
            }
        } else {
            let Some(kind) = ShotKind::from_item_id(item_id) else {
                return;
            };
            if !shot_rules::is_compatible(kind, item_id, weapon_rank.as_str()) {
                return;
            }
        }
        let owns = {
            let Ok(store) = self.store.lock() else {
                return;
            };
            store.character_by_id(char_id).is_some_and(|character| {
                character
                    .items
                    .iter()
                    .any(|item| i32::try_from(item.self_id).ok() == Some(item_id) && item.amount > 0)
            })
        };
        if !owns {
            return;
        }

        if let Some(session) = state.sessions.get_mut(&conn_id) {
            if enabled == 1 {
                session.auto_soulshots.insert(item_id);
            } else {
                session.auto_soulshots.remove(&item_id);
            }
        }
        let pkt = encode_auto_soul_shot(item_id, enabled == 1);
        queue_send(&mut state.sessions, conn_id, &pkt, outbound);
        if enabled == 1 {
            if is_beast_shot {
                super::shots::charge_first_beast_shot(
                    &self.world_data,
                    &self.store,
                    state,
                    conn_id,
                    item_id,
                    outbound,
                );
            } else {
                super::shots::charge_first_shot(
                    &self.world_data,
                    &self.store,
                    state,
                    conn_id,
                    item_id,
                    outbound,
                );
            }
        }
    }

    /// Handles `ExtendedRequest` (`0xd0`) sub-opcodes other than AutoSoulShot (`5`):
    /// the reference server ignores them, so this is an explicit no-op.
    pub(super) fn on_extended_other(&self) {}

    /// Handles `UserCommand` (`0xaa`): C4 clan-war list commands `88/89/90` answer
    /// with the system line; other commands are ignored like the reference handler.
    pub(super) fn on_user_command(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        command: i32,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        if !matches!(command, 88..=90) {
            return;
        }
        let Some((char_id, name)) = actor_in_world(state, conn_id) else {
            return;
        };
        let pkt = encode_speak(
            char_id as i32,
            CHAT_SYSTEM,
            &name,
            "No clans on this war list.",
        );
        queue_send(&mut state.sessions, conn_id, &pkt, outbound);
    }

    /// Handles `ShowBoard` (`0x57`): the native server does not expose a player
    /// community board yet, so an in-world request fails visibly.
    pub(super) fn on_show_board(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        send_action_failed_in_world(state, conn_id, outbound);
    }

    /// Handles `Recommend` (`0xb9`): atomically increments the selected visible
    /// player's `evalScore`, decrements the recommender's daily `recRemain`,
    /// refreshes `UserInfo`/`CharInfo`, and emits C4 system messages (`829..=833`,
    /// `898`, `1188`, `144`). Failures emit `ActionFailed (0x25)` before the message.
    pub(super) fn on_recommend(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        target_id: i32,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        let fail_with_msg =
            |state: &mut WorldState, outbound: &mut Vec<OutboundCmd>, sys_msg_id: i32| {
                let fail = encode_action_failed();
                let msg = encode_console_text(sys_msg_id, &[]);
                queue_send(&mut state.sessions, conn_id, &fail, outbound);
                queue_send(&mut state.sessions, conn_id, &msg, outbound);
            };
        let Some((source_char_id, selected_target, knows_target)) = state
            .sessions
            .get(&conn_id)
            .filter(|s| s.phase == ConnPhase::InWorld)
            .and_then(|s| {
                let actor = s.actor.as_ref()?;
                let target_i64 = i64::from(target_id);
                Some((
                    actor.char_id,
                    s.target_id,
                    s.known_actors.contains(&target_i64),
                ))
            })
        else {
            return;
        };
        let target_char_id = i64::from(target_id);
        if target_char_id <= 0 {
            fail_with_msg(state, outbound, SYSMSG_INVALID_TARGET);
            return;
        }
        if target_char_id == source_char_id {
            fail_with_msg(state, outbound, SYSMSG_REC_SELF);
            return;
        }
        let Some(target_conn) = state.char_to_conn.get(&target_char_id).copied() else {
            fail_with_msg(state, outbound, SYSMSG_INVALID_TARGET);
            return;
        };
        let target_in_world = state
            .sessions
            .get(&target_conn)
            .is_some_and(|s| s.phase == ConnPhase::InWorld && s.actor.is_some());
        if !target_in_world || selected_target != Some(target_id) || !knows_target {
            fail_with_msg(state, outbound, SYSMSG_INVALID_TARGET);
            return;
        }
        let epoch_now_ms = state.epoch_now_ms();
        let outcome = {
            let Ok(mut st) = self.store.lock() else {
                return;
            };
            st.give_recommendation(source_char_id, target_char_id, epoch_now_ms)
        };
        match outcome {
            Ok(res) => {
                let _ = refresh_actor_equipment_and_stats(
                    &self.world_data,
                    &self.store,
                    state,
                    conn_id,
                    true,
                    true,
                    false,
                    outbound,
                );
                let _ = refresh_actor_equipment_and_stats(
                    &self.world_data,
                    &self.store,
                    state,
                    target_conn,
                    true,
                    true,
                    false,
                    outbound,
                );
                let sender_msg = encode_console_text(
                    SYSMSG_REC_GIVEN,
                    &[
                        ConsoleParam::Text(&res.target_name),
                        ConsoleParam::Int {
                            kind: 1,
                            value: res.source_rec_remain,
                        },
                    ],
                );
                let target_msg = encode_console_text(
                    SYSMSG_REC_RECEIVED,
                    &[ConsoleParam::Text(&res.source_name)],
                );
                queue_send(&mut state.sessions, conn_id, &sender_msg, outbound);
                queue_send(&mut state.sessions, target_conn, &target_msg, outbound);
            }
            Err(RecommendError::SelfEval) => fail_with_msg(state, outbound, SYSMSG_REC_SELF),
            Err(RecommendError::LevelTooLow) => fail_with_msg(state, outbound, SYSMSG_REC_LEVEL),
            Err(RecommendError::Duplicate) => fail_with_msg(state, outbound, SYSMSG_REC_DUPLICATE),
            Err(RecommendError::Exhausted) => fail_with_msg(state, outbound, SYSMSG_REC_EXHAUSTED),
            Err(RecommendError::TargetFull) => fail_with_msg(state, outbound, SYSMSG_REC_TARGET_FULL),
            Err(RecommendError::InvalidTarget | RecommendError::Io(_)) => {
                fail_with_msg(state, outbound, SYSMSG_INVALID_TARGET)
            }
        }
    }

    /// Handles `CrystallizeItem` (`0x72`): crystallize has no native domain yet.
    pub(super) fn on_crystallize_item(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        _object_id: i32,
        _count: i32,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        send_action_failed_in_world(state, conn_id, outbound);
    }

    /// Handles `PetRename` (`0x89`).
    pub(super) fn on_pet_rename(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        name: &str,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        super::summon::on_pet_rename(&self.world_data, &self.store, state, conn_id, name, outbound);
    }

    /// Handles `PetUseItem` (`0x8a`).
    pub(super) fn on_pet_use_item(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        object_id: i32,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        super::summon::on_pet_use_item(
            &self.world_data,
            &self.store,
            state,
            conn_id,
            object_id,
            outbound,
        );
    }

    /// Handles `PetDepositItem` (`0x8b`).
    pub(super) fn on_pet_deposit_item(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        object_id: i32,
        amount: i32,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        super::summon::on_pet_deposit_item(
            &self.world_data,
            &self.store,
            state,
            conn_id,
            object_id,
            amount,
            outbound,
        );
    }

    /// Handles `PetWithdrawItem` (`0x8c`).
    pub(super) fn on_pet_withdraw_item(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        object_id: i32,
        amount: i32,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        super::summon::on_pet_withdraw_item(
            &self.world_data,
            &self.store,
            state,
            conn_id,
            object_id,
            amount,
            outbound,
        );
    }

    /// Handles `HennaList` (`0xba`).
    pub(super) fn on_henna_list(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        super::henna::send_henna_equip_list(
            &self.world_data,
            &self.store,
            state,
            conn_id,
            outbound,
        );
    }

    /// Handles `HennaItemInfo` (`0xbb`).
    pub(super) fn on_henna_item_info(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        symbol_id: i32,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        super::henna::send_henna_item_info(
            &self.world_data,
            &self.store,
            state,
            conn_id,
            symbol_id,
            outbound,
        );
    }

    /// Handles `HennaEquip` (`0xbc`).
    pub(super) fn on_henna_equip(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        symbol_id: i32,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        super::henna::equip_henna(
            &self.world_data,
            &self.store,
            state,
            conn_id,
            symbol_id,
            outbound,
        );
    }

    /// Handles `HennaRemoveList` (`0xbd`).
    pub(super) fn on_henna_remove_list(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        super::henna::send_henna_remove_list(
            &self.world_data,
            &self.store,
            state,
            conn_id,
            outbound,
        );
    }

    /// Handles `HennaItemRemoveInfo` (`0xbe`).
    pub(super) fn on_henna_item_remove_info(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        symbol_id: i32,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        super::henna::send_henna_item_remove_info(
            &self.world_data,
            &self.store,
            state,
            conn_id,
            symbol_id,
            outbound,
        );
    }

    /// Handles `HennaRemove` (`0xbf`).
    pub(super) fn on_henna_remove(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        symbol_id: i32,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        super::henna::remove_henna(
            &self.world_data,
            &self.store,
            state,
            conn_id,
            symbol_id,
            outbound,
        );
    }

    /// Handles `DlgAnswer` (`0xc5`).
    pub(super) fn on_dlg_answer(
        &self,
        state: &mut WorldState,
        conn_id: u64,
        message_id: i32,
        answer: i32,
        requester_id: i32,
        outbound: &mut Vec<OutboundCmd>,
    ) {
        super::skills::on_dlg_answer(
            &self.world_data,
            &self.store,
            state,
            conn_id,
            message_id,
            answer,
            requester_id,
            outbound,
        );
    }
}
