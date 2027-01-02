use super::*;

fn set_up(classes: &[u32]) -> LivingWorld {
    let mut l = team(classes);
    l.index_parties();
    l.spots = build_spots(world());
    l.hunt_index = HuntingSpots::build(&l.spots, 78);
    let s = l
        .spots
        .iter()
        .find(|s| s.npc_level == 7. && s.habitat.field != 0)
        .unwrap();
    for b in &mut l.bots {
        sync_bot_spot_location(b, s, true);
    }
    l
}

fn saved(b: &BotState) -> Value {
    serde_json::from_str(&bot_life_row(b, 5000).stats_json).unwrap()
}

#[test]
fn all_solo_outcomes_count_but_only_the_arrived_hunter_can_mark_a_field() {
    let mut l = set_up(&[0]);
    let b = &mut l.bots[0];
    let old = b.spot_id.clone();
    b.loc_x += 6400;
    assert!(!b.near_outcome(false, b.exp, 2000));
    b.deaths += 1;
    assert!(saved(b).get("spotRisk").is_none());
    b.loc_x -= 6400;
    assert!(!b.near_outcome(false, b.exp, 3000));
    b.deaths += 1;
    assert!(b.near_outcome(false, b.exp, 4000));
    b.deaths += 1;
    let s = saved(b);
    assert_eq!(s["fightsResolved"], 3);
    assert_eq!(s["spotRisk"]["windowFights"], 2.);
    assert_eq!(s["spotRisk"]["deathsAtEntry"], 1.);
    assert!(b.risk.avoids(&old));
    assert_eq!(b.risk.target(b.level), 3);
    let at = (b.loc_x, b.loc_y, b.loc_z);
    l.resolve_hunts(world(), &SimulationConfig::default(), 6000, false);
    let b = &l.bots[0];
    assert_eq!(l.work.risk_redirects, 1);
    assert_ne!(b.spot_id, old);
    assert!(b.mob_level <= 3.);
    assert_eq!(b.activity, "traveling");
    assert_eq!((b.loc_x, b.loc_y, b.loc_z), at);
    assert_eq!(l.work.npc_kills, 0, "a bot in transit cannot pull");
}

#[test]
fn losing_a_contest_moves_a_party_together_and_leaves_solo_history_alone() {
    let mut l = set_up(&[0, 0, 10]);
    let key = l.bots[0].spot_id.clone();
    l.contest_lost(2);
    assert!(l.avoids_with_party(&l.bots[0], &key));
    assert!(!l.bots[0].risk.avoids(&key));
    l.relocate_hunters(&[(2, true)], 3000);
    assert_eq!(l.work.risk_redirects, 3);
    for b in &l.bots {
        assert_eq!(b.spot_id, l.bots[0].spot_id);
        assert_ne!(b.spot_id, key);
        assert_eq!(b.activity, "traveling");
        assert!(b.errand.is_some());
        assert!(!b.risk.avoids(&key));
    }
    l.detach_bot_from_party(2);
    assert!(!l.avoids_with_party(&l.bots[0], &key));
}

#[test]
fn a_round_records_one_kill_for_a_party_and_no_failure_for_an_unfinished_slice() {
    let mut l = team(&[0, 0, 10]);
    l.index_parties();
    for b in &mut l.bots {
        b.mob_max_hp = 1.;
        b.mob_exp = 1.;
        b.next_resolve_ms = 16000;
    }
    let mut cfg = SimulationConfig::default();
    cfg.bot_population.background_party_enabled = true;
    l.resolve_hunts(world(), &cfg, 16000, false);
    let wins = l.work.npc_kills;
    assert!(wins > 0);
    let m = &saved(&l.bots[0])["partySpotRisk"];
    assert_eq!(m["rounds"], 1);
    assert_eq!(m["spotRisk"]["windowWins"], wins as f64);
    for b in &l.bots {
        assert!(saved(b).get("spotRisk").is_none());
        let row = saved(b);
        assert_eq!(row["fightsWon"], b.kills);
        assert_eq!(row["lifelongKills"], b.kills);
        assert_eq!(row["economyClock"], 16000);
    }
    let mut lone = team(&[0]);
    lone.bots[0].mob_max_hp = 1.0e8;
    lone.bots[0].next_resolve_ms = 1100;
    lone.resolve_hunts(world(), &cfg, 1100, false);
    let out = saved(&lone.bots[0]);
    assert_eq!(out["stepCount"], 1);
    assert_eq!(out["fightsResolved"], 0);
    assert!(out.get("spotRisk").is_none());
}

fn refusing_party(local: bool) -> LivingWorld {
    let mut l = team(&[0, 0]);
    l.index_parties();
    let mut danger = build_spots(world())
        .into_iter()
        .find(|s| s.npc_level == 7. && s.habitat.field != 0)
        .unwrap();
    danger.npc_id = DEADLY;
    danger.npc_max_hp = 5000.;
    danger.key = format!("native_spot_{DEADLY}_0");
    danger.habitat.field = 1;
    danger.habitat.production = 100.;
    danger.habitat.pulls = Some(Arc::new(crate::game_server::bots::hunting_spots::Pulls {
        mean: 5.,
        weights: vec![(5., 1.)],
    }));
    let mut copy = danger.clone();
    copy.key = format!("native_spot_{DEADLY}_1");
    copy.habitat.field = 2;
    let mut safe = danger.clone();
    safe.npc_id = MOB;
    safe.key = format!("native_spot_{MOB}_2");
    if !local {
        safe.habitat.field = 3
    }
    safe.habitat.pulls = None;
    safe.x += 1300;
    // Place the next spawn six seconds beyond melee reach. Even a local
    // change must spend the walk across two separate scheduler slices.
    let p = l.bots[0].profile.as_ref().unwrap();
    safe.spacing = p.attack_range + p.run_speed * 6.;
    for b in &mut l.bots {
        sync_bot_spot_location(b, &danger, true);
        let p = b.profile.as_mut().unwrap();
        p.stats.p_atk = 250.;
        p.stats.p_def = 90.;
        p.stats.p_atk_rnd = 0.;
        p.accuracy = 100.;
        p.tactics.attacks.clear();
        b.hp = b.max_hp;
        b.mp = b.max_mp;
        b.buffs.review = u64::MAX;
    }
    l.spots = vec![danger, copy, safe];
    l.hunt_index = HuntingSpots::build(&l.spots, 78);
    l.earning_index = grounds::earning::Index::build(world(), &l.spots, RateProfile::default());
    l
}

#[test]
fn declining_a_pull_finds_another_species_without_charging_a_loss_or_warping() {
    let mut l = refusing_party(true);
    let mut cfg = SimulationConfig::default();
    cfg.bot_population.background_party_enabled = true;
    let before = (l.bots[0].loc_x, l.bots[0].loc_y);
    let adena = l.bots[0].adena;
    l.resolve_hunts(world(), &cfg, 6000, false);
    assert_eq!(
        (
            l.work.declined_groups,
            l.work.retreats,
            l.work.local_prey_changes
        ),
        (1, 0, 2)
    );
    assert_eq!(l.work.npc_kills, 0);
    assert_eq!(l.bots[0].adena, adena);
    for b in &l.bots {
        assert_eq!(b.mob_id, MOB);
        assert_eq!((b.loc_x, b.loc_y), before);
        assert_eq!(saved(b)["fightsResolved"].as_u64().unwrap_or(0), 0);
        assert!(b.errand.is_none());
    }
    l.resolve_hunts(world(), &cfg, 11_000, false);
    assert_eq!(l.work.declined_groups, 1);
    assert_eq!(l.work.attacks, 0);
    assert_eq!(
        l.bots[0]
            .hunt
            .as_ref()
            .unwrap()
            .target
            .as_ref()
            .unwrap()
            .started,
        1_000
    );
    l.resolve_hunts(world(), &cfg, 16_000, false);
    assert!(l.work.attacks > 0);
}

#[test]
fn repeated_field_trips_before_the_first_outcome_keep_one_clock() {
    let mut l = set_up(&[0]);
    let b = &mut l.bots[0];
    b.learning = None;
    let goal = (b.spot_x, b.spot_y, b.spot_z);
    economy::march(b, goal, 1000);
    assert!(b.hunt_blockers(2000, 1000).is_empty());
    b.errand = None;
    b.activity = "hunting".into();
    b.activity_started_ms = 800_000;
    b.spot_x += 100;
    let second = (b.spot_x, b.spot_y, b.spot_z);
    economy::march(b, second, 900_000);
    assert_eq!(b.hunt_blockers(1_801_000, 1000), &["no_hunt_progress"]);
    b.errand = None;
    b.activity = "hunting".into();
    b.activity_started_ms = 1_802_000;
    assert_eq!(b.hunt_blockers(1_803_000, 1000), &["no_hunt_progress"]);
}

#[test]
fn recovery_history_is_bounded_and_rebased_without_counting_downtime() {
    let mut l = set_up(&[0]);
    let b = &mut l.bots[0];
    b.activity_started_ms = 1000;
    assert!(b.hunt_blockers(1_800_999, 0).is_empty());
    assert!(b.hunt_blockers(1_801_000, 1_800_000).is_empty());
    assert_eq!(b.hunt_blockers(1_801_000, 0), &["no_hunt_progress"]);
    b.activity = "traveling".into();
    assert!(b.hunt_blockers(1_801_000, 0).is_empty());
    for item in 1..=6 {
        b.record_recovery(1000 + i64::from(item), "empty_quiver", "visit_arrow_vendor", item);
    }
    b.record_recovery(1400, "empty_quiver", "visit_arrow_vendor", 6);
    let mut image = saved(b);
    crate::game_server::bots::living_world::recovery::restore(image.as_object_mut().unwrap(), 500);
    let rows = image["nativeRecovery"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0]["at"], 506);
    assert_eq!(rows[0]["lastAt"], 900);
    assert_eq!(rows[0]["count"], 2);
    assert_eq!(rows[3]["itemId"], 3);
    let mut stats = json!({"huntClock":{"at":1000.,"cycleMs":1000.,"onSpot":1000.,"total":1000.}});
    b.learning = learning::Journal::restore(stats.as_object_mut().unwrap(), 2_000_000, 0);
    let goal = (b.spot_x, b.spot_y, b.spot_z);
    economy::march(b, goal, 2_000_000);
    assert_eq!(b.hunt_blockers(2_000_001, 0), &["no_hunt_progress"]);
    assert!(b.hunt_blockers(2_000_001, 2_000_000).is_empty());
}

#[test]
fn no_safe_alternative_keeps_the_hunter_eligible_and_bounds_retries() {
    let mut l = refusing_party(true);
    let b = &mut l.bots[0];
    b.party_id = None;
    let mut stats = json!({"nativeRound":{"spot":b.spot_id,"ms":600000}});
    b.learning = learning::Journal::restore(stats.as_object_mut().unwrap(), 700000, 0);
    assert!(!l.recover_round(world(), 0, 700000));
    assert!(!l.recover_round(world(), 0, 701000));
    let b = &l.bots[0];
    assert!(!b.overdue_round());
    assert!(b.errand.is_none());
    let entry = &b.extra_stats["nativeRecovery"][0];
    assert_eq!(entry["action"], "no_safe_field");
    assert_eq!(entry["count"], 1);
}

#[test]
fn unresolved_solo_round_changes_field_only_at_a_safe_boundary() {
    let mut l = refusing_party(false);
    let b = &mut l.bots[0];
    let mut stats = json!({"nativeRound":{"spot":b.spot_id,"ms":600000}});
    b.learning = learning::Journal::restore(stats.as_object_mut().unwrap(), 700000, 0);
    assert!(!l.recover_round(world(), 0, 700000), "party");
    let b = &mut l.bots[0];
    b.party_id = None;
    b.kill_progress = 0.5;
    assert!(!l.recover_round(world(), 0, 700000), "current fight");
    let b = &mut l.bots[0];
    b.kill_progress = 0.;
    b.extra_stats.insert("earning".into(), json!({"command":true}));
    assert!(!l.recover_round(world(), 0, 700000), "player order");
    let b = &mut l.bots[0];
    b.extra_stats.remove("earning");
    let before = (b.loc_x, b.loc_y, b.kills, b.exp);
    assert_eq!(b.hunt_blockers(700000, 0), &["unresolved_round"]);
    assert!(l.recover_round(world(), 0, 700000));
    let b = &l.bots[0];
    assert_eq!((b.loc_x, b.loc_y, b.kills, b.exp), before);
    assert_eq!(b.spot_id, l.spots[2].key);
    assert_eq!(b.activity, "traveling");
    assert!(!b.overdue_round());
    assert_eq!(saved(b)["nativeRecovery"][0]["action"], "change_field");
    assert_eq!(b.stalled_spot(701000), Some(l.spots[0].key.as_str()));
    assert_eq!(b.stalled_spot(2_500_000), None);
    l.bots[0].kills += 1;
    assert_eq!(l.bots[0].stalled_spot(702000), None);
}

#[test]
fn remote_replacement_has_a_real_trip_and_skips_the_second_unsafe_field() {
    let mut l = refusing_party(false);
    let before = l.bots[0].loc_x;
    l.find_prey(world(), 1, 6000);
    assert_eq!(l.work.safer_prey_trips, 2);
    for b in &l.bots {
        assert_eq!(b.spot_id, l.spots[2].key);
        assert_eq!(b.activity, "traveling");
        assert_eq!(b.loc_x, before);
        assert!(b.errand.is_some());
    }
}

// Both fields offer the same easy monster. The more profitable one only
// spawns packs that this hunter cannot pull, the other also offers singles.
fn solo_pack_routes() -> LivingWorld {
    use crate::game_server::bots::hunting_spots::Pulls;
    let mut l = refusing_party(false);
    l.parties.clear();
    l.bots.truncate(1);
    l.bots[0].party_id = None;
    l.index_parties();
    let mut pack = l.spots[2].clone();
    pack.key = format!("native_spot_{MOB}_0");
    pack.npc_exp = 1000.;
    pack.habitat.pulls = Some(Arc::new(Pulls {
        weights: vec![(1., 0.), (12., 1.)],
        mean: 12.,
    }));
    let mut mixed = pack.clone();
    mixed.key = format!("native_spot_{MOB}_1");
    mixed.habitat.field += 1;
    mixed.x += 1000;
    mixed.npc_exp = 100.;
    mixed.habitat.pulls = Some(Arc::new(Pulls {
        weights: vec![(1., 0.5), (12., 0.5)],
        mean: 6.5,
    }));
    l.spots = vec![pack, mixed];
    l.hunt_index = HuntingSpots::build(&l.spots, 78);
    l
}

#[test]
fn earning_review_does_not_send_a_solo_hunter_back_to_a_refused_pack() {
    let w = world();
    let mut l = solo_pack_routes();
    l.suppliers = economy::Suppliers::build(w);
    l.suppliers.progression_cap = 78;
    l.hunt_prices.refresh(&l.suppliers, &l.market_counters);
    l.spots[0].npc_exp = 100_000.;
    l.earning_index = grounds::earning::Index::build(w, &l.spots, RateProfile::default());
    let b = &mut l.bots[0];
    sync_bot_spot_location(b, &l.spots[1], true);
    b.kills = 12;
    b.adena = 500_000;
    b.home_region.clear();
    // The income forecast favours the pack, but combat only admits singles here.
    b.profile.as_mut().unwrap().stats.p_atk = 1000.;

    let mut room = 2;
    assert!(!l.review_earning(w, 0, 6000, &mut room));
    assert_eq!(l.work.earning_candidates, 1);
    assert_eq!(l.bots[0].extra_stats["earning"]["spotId"], l.spots[1].key);
    assert!(l.bots[0].errand.is_none());

    // Once singles spawn there too, the same profitable route should win.
    l.spots[0].habitat.pulls = l.spots[1].habitat.pulls.clone();
    assert!(l.review_earning(w, 0, 1_000_000, &mut room));
    assert_eq!(l.bots[0].spot_id, l.spots[0].key);
}

#[test]
fn solo_safety_skips_an_impossible_pack_and_accepts_a_mixed_field() {
    let mut l = solo_pack_routes();
    let b = &l.bots[0];
    let unfiltered = l.hunt_index.safer(&l.spots, world(), b, 6000, |_| true).unwrap();
    assert_eq!(unfiltered.key, l.spots[0].key);
    l.resolve_hunts(world(), &SimulationConfig::default(), 6000, false);
    assert_eq!(l.bots[0].spot_id, l.spots[1].key);
    assert_eq!(l.bots[0].activity, "traveling");
    assert_eq!(l.work.declined_groups, 0);
}

#[test]
fn forced_solo_departure_regenerates_mana_until_a_pack_is_possible() {
    use crate::game_server::bots::hunting_spots::Ground;
    let mut l = team_at_level(&[12], 55);
    let mut field = solo_pack_routes().spots.pop().unwrap();
    field.habitat.ground = Ground::default();
    l.spots = vec![field];
    l.hunt_index = HuntingSpots::build(&l.spots, 78);
    let b = &mut l.bots[0];
    b.ground = Ground::for_area("catacomb_test", 70, 80);
    b.mp = 0.;
    assert!(b.must_leave_ground());
    let regen = b.profile.as_ref().unwrap().mp_regen
        * l2_stat_core::regen_state_multiplier(false, false);
    let cfg = SimulationConfig::default();
    l.resolve_hunts(world(), &cfg, 6000, false);
    assert_eq!(l.work.ground_waits, 1);
    assert!((l.bots[0].mp - 5. * regen).abs() < 1e-6);
    l.resolve_hunts(world(), &cfg, 6000, false);
    assert!((l.bots[0].mp - 5. * regen).abs() < 1e-6);
    for step in 1..=120 {
        l.resolve_hunts(world(), &cfg, 6000 + step * RESOLVE_MS, false);
        if l.bots[0].errand.is_some() {
            break;
        }
    }
    let b = &l.bots[0];
    assert_eq!(b.activity, "traveling");
    assert_eq!(b.spot_id, l.spots[0].key);
    assert_eq!((b.kills, b.kill_progress), (0, 0.));
    assert_eq!(l.work.attacks, 0);
}

#[test]
fn forced_solo_departure_cannot_reselect_a_refused_pack_as_fallback() {
    let mut l = solo_pack_routes();
    l.spots.truncate(1);
    l.hunt_index = HuntingSpots::build(&l.spots, 78);
    l.earning_index = Default::default();
    l.leave_ground(world(), 0, 6000);
    assert_eq!(l.work.ground_waits, 1);
    assert!(l.bots[0].errand.is_none());
    l.spots[0].habitat.pulls = None;
    l.leave_ground(world(), 0, 11000);
    assert_eq!(l.bots[0].spot_id, l.spots[0].key);
    assert!(l.bots[0].errand.is_some());
}

#[test]
fn an_absent_peer_or_player_command_defers_the_search_and_does_not_reassign_the_party() {
    let mut l = refusing_party(false);
    l.bots[0].phase = "hot".into();
    l.find_prey(world(), 1, 6000);
    assert!(l.bots.iter().all(|b| b.mob_id == DEADLY));
    assert_eq!(l.bots[0].next_resolve_ms, 6000);
    assert!((21000..26000).contains(&l.bots[1].next_resolve_ms));
    l.bots[0].phase = "cold".into();
    l.bots[0]
        .extra_stats
        .insert("earning".into(), serde_json::json!({"command":true}));
    l.find_prey(world(), 1, 30000);
    assert!(l.bots.iter().all(|b| b.mob_id == DEADLY));
    assert_eq!(l.work.prey_waits, 2);
    assert_eq!(l.work.safer_prey_trips, 0);
}

#[test]
fn a_source_stall_and_a_deep_blue_move_are_one_shot_wakeups() {
    let mut l = set_up(&[0]);
    let b = &mut l.bots[0];
    b.party_id = None;
    b.activity = "hunting".into();
    b.extra_stats
        .insert("earning".into(), json!({"spotId":b.spot_id}));
    b.extra_stats
        .insert("equipmentPlan".into(), json!({"stall":{"kills":2}}));
    b.decisions.mind.clear(situations::ALL);
    b.level = 16;
    b.check_level(&mut l.trace, 15, world(), &l.hunt_index, &l.spots, 1000);
    assert_eq!(b.decisions.mind.woken, 0);
    b.level = 17;
    b.check_level(&mut l.trace, 16, world(), &l.hunt_index, &l.spots, 1500);
    assert_eq!(b.decisions.mind.woken, situations::EARNING);
    for i in 1..=3 {
        b.decisions.mind.clear(situations::ALL);
        let baseline = b.fight_facts();
        b.near_outcome(true, b.exp, 2000 * i);
        b.check_fight(&mut l.trace, baseline, 2000 * i);
        assert_eq!(
            b.decisions.mind.woken,
            if i == 2 {
                situations::BUILD | situations::GEAR
            } else {
                0
            }
        );
    }
}

#[test]
fn a_held_rebuff_is_not_repeated_during_one_outing_and_a_rest_releases_it() {
    let mut l = set_up(&[0]);
    let b = &mut l.bots[0];
    b.party_id = None;
    b.activity = "hunting".into();
    b.phase = "hot".into();
    b.decisions.mind.clear(situations::ALL);
    b.check_coverage(&mut l.trace, 2_000);
    assert!(!b.can_renew(2_000));
    assert_eq!(b.decisions.mind.woken, 0);
    b.rest_event(&mut l.trace, 2_200);
    assert_eq!(b.decisions.mind.woken, situations::REBUFF);
    assert!(b.can_renew(2_200));
    b.chose_rebuff(&mut l.trace, Rebuff::Provider(42), 2_300);
    b.check_coverage(&mut l.trace, 2_500);
    b.rest_event(&mut l.trace, 2_600);
    assert_eq!(b.decisions.mind.woken, 0);
    assert_eq!(
        saved(b)["rebuff"],
        json!({"via":"buffer","at":2300,"providerId":null,"done":true})
    );
    assert_eq!(saved(b)["buffed"], 0);
}

#[test]
fn pending_receipts_follow_the_accepted_actor_once_even_through_a_checkpoint() {
    use situations::{ALL, BUILD, Decisions, EARNING, Event};
    let mut l = set_up(&[0]);
    let b = &mut l.bots[0];
    b.decisions.mind.clear(ALL);
    let mut proposed = b.clone();
    proposed.post(Event::GoalDone);
    proposed.post(Event::Karma);
    proposed.post(Event::GoalDone);
    b.flush_outcomes(&mut l.trace, 3000);
    assert!(saved(b).get("nativeOutcomes").is_none());
    assert_eq!(b.decisions.mind.woken, 0);

    let mut image = saved(&proposed);
    assert_eq!(
        image["nativeOutcomes"],
        json!(["goal_done:goal", "karma_changed"])
    );
    image["nativeOutcomes"]
        .as_array_mut()
        .unwrap()
        .push(json!("unknown"));
    b.decisions = Decisions::restore(image.as_object_mut().unwrap());
    assert!(image.get("nativeOutcomes").is_none());
    b.flush_outcomes(&mut l.trace, 4000);
    assert!(saved(b).get("nativeOutcomes").is_none());
    assert_eq!(b.decisions.mind.woken, BUILD | EARNING);
    b.decisions.mind.clear(ALL);
    b.flush_outcomes(&mut l.trace, 4001);
    assert_eq!(b.decisions.mind.woken, 0);
}

#[test]
fn recorded_economics_survives_handoff_and_uses_a_legacy_kill_count_once() {
    use situations::Decisions;
    let mut l = set_up(&[0]);
    l.started_ms = 9000;
    l.bots[0].last_resolved_ms = 8500;
    let mut stats = json!({"frustration":0.6,"playedHours":2.5,"economyClock":3500});
    l.bots[0].decisions = Decisions::restore_life(stats.as_object_mut().unwrap(), 88);
    l.record_economy_round(world(), 0, 10000, 2, false);
    let mut image = saved(&l.bots[0]);
    assert_eq!(image["lifelongKills"], 90);
    assert_eq!(image["playedHours"], 2.5);
    assert_eq!(image["economyClock"], 10000);
    assert!((image["frustration"].as_f64().unwrap() - (0.6 - 2. / 90.)).abs() < 1e-12);
    let restored = Decisions::restore_life(image.as_object_mut().unwrap(), 120);
    assert!(image.get("lifelongKills").is_none());
    assert!(image.get("economyClock").is_none());
    l.bots[0].decisions = restored;
    l.knowledge_disabled = true;
    l.bots[0].phase = "hot".into();
    l.record_economy_round(world(), 0, 3_610_000, 1, false);
    let image = saved(&l.bots[0]);
    assert_eq!(image["lifelongKills"], 90);
    assert_eq!(image["playedHours"], 3.5);
    l.bots[0].phase = "cold".into();
    l.record_economy_round(world(), 0, 3_610_000, 0, true);
    let after = saved(&l.bots[0]);
    assert_eq!(after["playedHours"], 3.5);
    assert!(after["frustration"].as_f64().unwrap() > image["frustration"].as_f64().unwrap());
    let mut stats = json!({"lifelongKills":0,"economyClock":5000});
    assert_eq!(
        Decisions::restore_life(stats.as_object_mut().unwrap(), 88)
            .progress
            .lifelong_kills,
        0
    );
}
