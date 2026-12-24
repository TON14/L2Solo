//! Unified Layer 1 (Base C4 Game, 0 bots) live TCP & catalog oracle suite.
//!
//! All oracle modules follow strict judge/executor separation:
//! - Freshly bootstrapped isolated `--no-default-features` server instances
//! - ZERO manual SQL `INSERT`/`UPDATE`/`DELETE` outcome seeding
//! - Read-only SQLite inspection via `OpenFlags::SQLITE_OPEN_READ_ONLY`
//! - Paired positive + negative controls on the same fixture
//! - Collects every `PASS` and `FAIL` verdict without short-circuiting

pub mod c4_combat_skills;
pub mod c4_endgame_systems;
pub mod c4_party_pets_ai;
pub mod c4_services_world;
pub mod clans_economy_endgame;
pub mod combat_ai_pets;
pub mod lobby_relog;
pub(crate) mod parity_helpers;
pub mod town_npcs;
pub mod world_npc_sweep;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags};
use serde::Serialize;

use crate::checker::ConformanceReportResult;
use crate::cli::OracleModuleName;

/// Verdict status for one oracle check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum OracleStatus {
    Pass,
    Fail,
}

impl OracleStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
        }
    }
}

/// One structured check verdict emitted by an oracle module.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OracleCheck {
    pub id: String,
    pub group: String,
    pub status: OracleStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<String>,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

/// Result of running one oracle module.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OracleModuleResult {
    pub module: String,
    pub groups: Vec<String>,
    pub elapsed_ms: u64,
    pub pass_count: usize,
    pub fail_count: usize,
    pub checks: Vec<OracleCheck>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_log_tail: Option<String>,
}

/// Structured entry in the `--strict` red-bug inventory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RedBugEntry {
    pub id: String,
    pub group: String,
    pub pillar: String,
    pub severity: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<String>,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

/// Aggregate result across all 8 live TCP & catalog oracle modules.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OracleSuiteResult {
    pub ok: bool,
    pub total_elapsed_ms: u64,
    pub pass_count: usize,
    pub fail_count: usize,
    pub modules: Vec<OracleModuleResult>,
}

/// Shared configuration passed into every oracle module.
#[derive(Clone, Debug)]
pub struct OracleConfig {
    pub repo_root: PathBuf,
    pub binary_path: PathBuf,
    pub data_dir: PathBuf,
    pub timeout: Duration,
}

/// Accumulates verdicts inside one oracle module without short-circuiting.
pub struct OracleCtx {
    pub module: &'static str,
    pub checks: Vec<OracleCheck>,
    pub server_log_tail: Option<String>,
}

impl OracleCtx {
    pub fn new(module: &'static str) -> Self {
        Self {
            module,
            checks: Vec::new(),
            server_log_tail: None,
        }
    }

    pub fn pass(&mut self, id: impl Into<String>, group: &str, message: impl Into<String>) {
        self.checks.push(OracleCheck {
            id: id.into(),
            group: group.to_string(),
            status: OracleStatus::Pass,
            issue_ref: None,
            rule_id: None,
            message: message.into(),
            evidence: None,
        });
    }

    pub fn pass_with_rule(
        &mut self,
        id: impl Into<String>,
        group: &str,
        rule_id: &str,
        message: impl Into<String>,
    ) {
        self.checks.push(OracleCheck {
            id: id.into(),
            group: group.to_string(),
            status: OracleStatus::Pass,
            issue_ref: None,
            rule_id: Some(rule_id.to_string()),
            message: message.into(),
            evidence: None,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn fail(
        &mut self,
        id: impl Into<String>,
        group: &str,
        issue_ref: Option<&str>,
        rule_id: Option<&str>,
        message: impl Into<String>,
        evidence: Option<String>,
    ) {
        self.checks.push(OracleCheck {
            id: id.into(),
            group: group.to_string(),
            status: OracleStatus::Fail,
            issue_ref: issue_ref.map(ToString::to_string),
            rule_id: rule_id.map(ToString::to_string),
            message: message.into(),
            evidence,
        });
    }

    pub fn into_result(self, groups: &[&str], elapsed_ms: u64) -> OracleModuleResult {
        let mut pass_count = 0usize;
        let mut fail_count = 0usize;
        for c in &self.checks {
            match c.status {
                OracleStatus::Pass => pass_count += 1,
                OracleStatus::Fail => fail_count += 1,
            }
        }
        OracleModuleResult {
            module: self.module.to_string(),
            groups: groups.iter().map(|s| (*s).to_string()).collect(),
            elapsed_ms,
            pass_count,
            fail_count,
            checks: self.checks,
            server_log_tail: self.server_log_tail,
        }
    }
}

/// Opens an isolated server SQLite database strictly read-only.
///
/// Oracles MUST use this helper instead of read-write connections to uphold
/// zero manual SQL outcome seeding.
pub fn open_db_readonly(db_path: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("Failed opening read-only SQLite DB {}: {e}", db_path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| format!("Failed setting read-only SQLite busy_timeout: {e}"))?;
    Ok(conn)
}

/// Runs one diagnostic live TCP & catalog oracle module without short-circuiting.
pub fn run_oracle_module(module: OracleModuleName, config: &OracleConfig) -> OracleModuleResult {
    match module {
        OracleModuleName::LobbyRelog => lobby_relog::run(config),
        OracleModuleName::TownNpcs => town_npcs::run(config),
        OracleModuleName::CombatAiPets => combat_ai_pets::run(config),
        OracleModuleName::ClansEconomyEndgame => clans_economy_endgame::run(config),
        OracleModuleName::C4ServicesWorld => c4_services_world::run(config),
        OracleModuleName::C4CombatSkills => c4_combat_skills::run(config),
        OracleModuleName::C4PartyPetsAi => c4_party_pets_ai::run(config),
        OracleModuleName::C4EndgameSystems => c4_endgame_systems::run(config),
    }
}

fn panicked_module_result(module: &'static str, elapsed_ms: u64) -> OracleModuleResult {
    let mut ctx = OracleCtx::new(module);
    ctx.fail(
        format!("{module}::worker_thread_panicked"),
        module,
        None,
        None,
        format!("Oracle worker thread for `{module}` panicked unexpectedly"),
        None,
    );
    ctx.into_result(&[module], elapsed_ms)
}

/// Runs all 8 isolated ephemeral-port live TCP & catalog oracle modules concurrently
/// via `std::thread::scope`, preserving deterministic module ordering in the result.
pub fn run_all_oracles(config: &OracleConfig) -> OracleSuiteResult {
    let start = Instant::now();
    let modules = std::thread::scope(|s| {
        let h_lobby = s.spawn(|| lobby_relog::run(config));
        let h_towns = s.spawn(|| town_npcs::run(config));
        let h_combat = s.spawn(|| combat_ai_pets::run(config));
        let h_endgame = s.spawn(|| clans_economy_endgame::run(config));
        let h_p_services = s.spawn(|| c4_services_world::run(config));
        let h_p_combat = s.spawn(|| c4_combat_skills::run(config));
        let h_p_party = s.spawn(|| c4_party_pets_ai::run(config));
        let h_p_endgame = s.spawn(|| c4_endgame_systems::run(config));

        let elapsed = || u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        vec![
            h_lobby
                .join()
                .unwrap_or_else(|_| panicked_module_result("lobby_relog", elapsed())),
            h_towns
                .join()
                .unwrap_or_else(|_| panicked_module_result("town_npcs", elapsed())),
            h_combat
                .join()
                .unwrap_or_else(|_| panicked_module_result("combat_ai_pets", elapsed())),
            h_endgame
                .join()
                .unwrap_or_else(|_| panicked_module_result("clans_economy_endgame", elapsed())),
            h_p_services
                .join()
                .unwrap_or_else(|_| panicked_module_result("c4_services_world", elapsed())),
            h_p_combat
                .join()
                .unwrap_or_else(|_| panicked_module_result("c4_combat_skills", elapsed())),
            h_p_party
                .join()
                .unwrap_or_else(|_| panicked_module_result("c4_party_pets_ai", elapsed())),
            h_p_endgame
                .join()
                .unwrap_or_else(|_| panicked_module_result("c4_endgame_systems", elapsed())),
        ]
    });

    let mut pass_count = 0usize;
    let mut fail_count = 0usize;
    for m in &modules {
        pass_count += m.pass_count;
        fail_count += m.fail_count;
    }

    OracleSuiteResult {
        ok: fail_count == 0,
        total_elapsed_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        pass_count,
        fail_count,
        modules,
    }
}

/// Base INI used by isolated Layer 1 oracle servers (0 bots, observer enabled, zero auth for fast local TCP).
pub fn oracle_base_ini_content() -> &'static str {
    "[AuthServer]\n\
     hostname = 127.0.0.1\n\
     port = 0\n\
     \n\
     [GameServer]\n\
     hostname = 127.0.0.1\n\
     port = 0\n\
     allowDirectZeroAuth = true\n\
     \n\
     [WorldObserver]\n\
     enabled = true\n\
     hostname = 127.0.0.1\n\
     port = 0\n\
     \n\
     [BotPopulation]\n\
     enabled = false\n\
     backgroundResolverEnabled = false\n\
     backgroundPartyEnabled = false\n\
     opportunisticRaidsEnabled = false\n\
     starterBotsPerRace = 0\n\
     maxPlayingPopulation = 0\n\
     maxBots = 0\n\
     generatedColdBatchSize = 0\n\
     activationRadius = 0\n\
     \n\
     [ClanSimulation]\n\
     enabled = false\n\
     \n\
     [ClanWars]\n\
     enabled = false\n\
     \n\
     [Sieges]\n\
     enabled = true\n\
     botSieges = false\n\
     \n\
     [SevenSigns]\n\
     botParticipation = false\n"
}

/// Returns `true` when `dir` contains at least one lowercase `<rx>_<ry>.l2j` geodata file (`0..=40`).
pub(crate) fn dir_has_geodata_file(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.filter_map(Result::ok).any(|e| {
        let p = e.path();
        if !p.is_file() {
            return false;
        }
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        let Some(stem) = name.strip_suffix(".l2j") else {
            return false;
        };
        let Some((rx_s, ry_s)) = stem.split_once('_') else {
            return false;
        };
        !rx_s.is_empty()
            && !ry_s.is_empty()
            && rx_s.bytes().all(|b| b.is_ascii_digit())
            && ry_s.bytes().all(|b| b.is_ascii_digit())
            && rx_s.parse::<u8>().is_ok_and(|v| v <= 40)
            && ry_s.parse::<u8>().is_ok_and(|v| v <= 40)
    })
}

/// Build an isolated env map enforcing `TZ=UTC` and stripping `L2NODE_GEODATA_DIR`.
pub fn oracle_env() -> HashMap<String, String> {
    let mut env = crate::checker::current_env_map();
    env.insert("TZ".to_string(), "UTC".to_string());
    env.remove("L2NODE_GEODATA_DIR");
    env
}

/// Build an isolated env map enforcing `TZ=UTC` and pointing `L2NODE_GEODATA_DIR`
/// at `data_dir/Geodata` when real lowercase `<rx>_<ry>.l2j` files exist on disk.
pub fn oracle_env_with_geodata(data_dir: &Path) -> HashMap<String, String> {
    let mut env = oracle_env();
    let geo_dir = data_dir.join("Geodata");
    if geo_dir.is_dir() && dir_has_geodata_file(&geo_dir) {
        env.insert(
            "L2NODE_GEODATA_DIR".to_string(),
            geo_dir.to_string_lossy().into_owned(),
        );
    }
    env
}

// ---------------------------------------------------------------------------
// Exhaustive 63-rule coverage matrix (54 unsupported + 9 not-executed)
// ---------------------------------------------------------------------------

/// Pillar assigned to cover a conformance rule that is currently `unsupported` or `not-executed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleCoverageTarget {
    LiveOracle(&'static str),
    LeanFsm(&'static str),
    DataAudit(&'static str),
}

impl RuleCoverageTarget {
    pub fn kind_str(self) -> &'static str {
        match self {
            Self::LiveOracle(_) => "live_oracle",
            Self::LeanFsm(_) => "lean_fsm",
            Self::DataAudit(_) => "data_audit",
        }
    }

    pub fn target_str(self) -> &'static str {
        match self {
            Self::LiveOracle(s) | Self::LeanFsm(s) | Self::DataAudit(s) => s,
        }
    }
}

/// Mapping from a non-pass conformance rule ID to its owning verifier target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuleCoverageEntry {
    pub rule_id: &'static str,
    pub group: &'static str,
    pub target: RuleCoverageTarget,
    pub issue_ref: Option<&'static str>,
}

/// Exhaustive matrix covering all 54 `unsupported` and 9 `not-executed` rules.
pub const RULE_COVERAGE_MATRIX: &[RuleCoverageEntry] = &[
    // --- unsupported (54) ---
    RuleCoverageEntry {
        rule_id: "alliance.management",
        group: "clans_wars_alliances_kh_sieges",
        target: RuleCoverageTarget::LiveOracle("clans_economy_endgame::alliance_management"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "arena.giran_zone",
        group: "arena_olympiad_ssq_rift_fishing_epics",
        target: RuleCoverageTarget::LiveOracle("clans_economy_endgame::arena_giran_zone"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "clan.level_up_cost",
        group: "clans_wars_alliances_kh_sieges",
        target: RuleCoverageTarget::LiveOracle("clans_economy_endgame::clan_level_up_cost"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "clan_hall.functions",
        group: "clans_wars_alliances_kh_sieges",
        target: RuleCoverageTarget::LiveOracle("clans_economy_endgame::clan_hall_functions"),
        issue_ref: Some("TON14/L2Solo#212"),
    },
    RuleCoverageEntry {
        rule_id: "clan_war.period_and_cooldown",
        group: "clans_wars_alliances_kh_sieges",
        target: RuleCoverageTarget::LiveOracle("clans_economy_endgame::clan_war_lifecycle"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "damage.target_modifiers",
        group: "combat_skills_sa_effects",
        target: RuleCoverageTarget::LiveOracle("combat_ai_pets::damage_target_modifiers"),
        issue_ref: Some("TON14/L2Solo#293"),
    },
    RuleCoverageEntry {
        rule_id: "death.npc_kill_item_drop",
        group: "combat_skills_sa_effects",
        target: RuleCoverageTarget::LiveOracle("combat_ai_pets::npc_kill_item_drop"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "drop.ground_scatter_and_instances",
        group: "economy_shops_wh_trade_craft_manor",
        target: RuleCoverageTarget::LiveOracle("clans_economy_endgame::ground_drop_lifecycle"),
        issue_ref: Some("TON14/L2Solo#485"),
    },
    RuleCoverageEntry {
        rule_id: "effect.damage_reflection",
        group: "combat_skills_sa_effects",
        target: RuleCoverageTarget::DataAudit("combat_ai_pets::equipment_reflect_catalog_audit"),
        issue_ref: Some("TON14/L2Solo#486"),
    },
    RuleCoverageEntry {
        rule_id: "effect.expiry_persistence",
        group: "lobby_relog_macros_shortcuts",
        target: RuleCoverageTarget::LiveOracle("lobby_relog::buff_and_effect_relog_persistence"),
        issue_ref: Some("TON14/L2Solo#293"),
    },
    RuleCoverageEntry {
        rule_id: "geodata.barrier_garden_of_eva",
        group: "mob_ai_geodata_doors",
        target: RuleCoverageTarget::LeanFsm("formal/c4-spec:C4Spec.Geodata.gardenBlocks"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "geodata.barrier_siege",
        group: "mob_ai_geodata_doors",
        target: RuleCoverageTarget::LeanFsm("formal/c4-spec:C4Spec.Geodata.siegeBlocks"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "geodata.los",
        group: "mob_ai_geodata_doors",
        target: RuleCoverageTarget::LiveOracle("combat_ai_pets::geodata_los_and_doors"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "karma.access_restrictions",
        group: "combat_skills_sa_effects",
        target: RuleCoverageTarget::LeanFsm("formal/c4-spec:C4Spec.PvpParty.gatekeeperRefuses"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "karma.pk_state",
        group: "combat_skills_sa_effects",
        target: RuleCoverageTarget::LeanFsm("formal/c4-spec:C4Spec.Karma.pkKillKarma"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "manor.order_and_trade",
        group: "economy_shops_wh_trade_craft_manor",
        target: RuleCoverageTarget::LiveOracle("clans_economy_endgame::manor_order_and_trade"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "noblesse.grant_and_status",
        group: "arena_olympiad_ssq_rift_fishing_epics",
        target: RuleCoverageTarget::LiveOracle("clans_economy_endgame::noblesse_grant_and_status"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "npc.ai.combat_loop",
        group: "mob_ai_geodata_doors",
        target: RuleCoverageTarget::LiveOracle("combat_ai_pets::mob_ai_combat_loop"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "npc.grand_boss_overlay",
        group: "arena_olympiad_ssq_rift_fishing_epics",
        target: RuleCoverageTarget::DataAudit("clans_economy_endgame::grand_boss_catalog_audit"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "npc.raid_entity_balance",
        group: "arena_olympiad_ssq_rift_fishing_epics",
        target: RuleCoverageTarget::DataAudit("clans_economy_endgame::raid_entity_balance_audit"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "npc.strong_type_max_hp_mul",
        group: "mob_ai_geodata_doors",
        target: RuleCoverageTarget::DataAudit("combat_ai_pets::strong_type_hp_mul_audit"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "olympiad.competition",
        group: "arena_olympiad_ssq_rift_fishing_epics",
        target: RuleCoverageTarget::LiveOracle("clans_economy_endgame::olympiad_competition"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "olympiad.hero_selection_and_status",
        group: "arena_olympiad_ssq_rift_fishing_epics",
        target: RuleCoverageTarget::LiveOracle("clans_economy_endgame::olympiad_hero_status"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "party.membership_invariants",
        group: "clans_wars_alliances_kh_sieges",
        target: RuleCoverageTarget::LiveOracle("clans_economy_endgame::party_lifecycle"),
        issue_ref: Some("TON14/L2Solo#298"),
    },
    RuleCoverageEntry {
        rule_id: "party.reward_scope",
        group: "clans_wars_alliances_kh_sieges",
        target: RuleCoverageTarget::LiveOracle("clans_economy_endgame::party_reward_scope"),
        issue_ref: Some("TON14/L2Solo#298"),
    },
    RuleCoverageEntry {
        rule_id: "prototype.geodata_model",
        group: "mob_ai_geodata_doors",
        target: RuleCoverageTarget::LeanFsm("formal/c4-spec:C4Spec.Geodata.decodeRegionBlock"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "pvp.config_defaults",
        group: "combat_skills_sa_effects",
        target: RuleCoverageTarget::LeanFsm("formal/c4-spec:C4Spec.Config.defaultPvpConfig"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "pvp.kill_tally",
        group: "combat_skills_sa_effects",
        target: RuleCoverageTarget::LeanFsm("formal/c4-spec:C4Spec.Pvp.tallyAfterKill"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "quest.declarative_drop_rules",
        group: "npc_dialogs_town_services",
        target: RuleCoverageTarget::DataAudit("town_npcs::quest_data_integrity_audit"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "quest.quest_spawn_ownership",
        group: "npc_dialogs_town_services",
        target: RuleCoverageTarget::DataAudit("town_npcs::quest_data_integrity_audit"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "quest.recipe_field_contract",
        group: "economy_shops_wh_trade_craft_manor",
        target: RuleCoverageTarget::DataAudit("clans_economy_endgame::recipe_catalog_audit"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "quest.third_profession_routes",
        group: "npc_dialogs_town_services",
        target: RuleCoverageTarget::DataAudit("town_npcs::quest_data_integrity_audit"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "regen.posture_residence",
        group: "combat_skills_sa_effects",
        target: RuleCoverageTarget::LiveOracle("combat_ai_pets::posture_regen_check"),
        issue_ref: Some("TON14/L2Solo#297"),
    },
    RuleCoverageEntry {
        rule_id: "sa.weapon_procs",
        group: "combat_skills_sa_effects",
        target: RuleCoverageTarget::LiveOracle("combat_ai_pets::sa_weapon_procs"),
        issue_ref: Some("TON14/L2Solo#293"),
    },
    RuleCoverageEntry {
        rule_id: "seven_signs.cycle_periods",
        group: "arena_olympiad_ssq_rift_fishing_epics",
        target: RuleCoverageTarget::LiveOracle("clans_economy_endgame::seven_signs_cycle"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "seven_signs.dungeon_access",
        group: "arena_olympiad_ssq_rift_fishing_epics",
        target: RuleCoverageTarget::LiveOracle("clans_economy_endgame::seven_signs_dungeon_access"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "seven_signs.priest_blessing",
        group: "arena_olympiad_ssq_rift_fishing_epics",
        target: RuleCoverageTarget::LiveOracle("clans_economy_endgame::seven_signs_priest_blessing"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "seven_signs.record_item",
        group: "arena_olympiad_ssq_rift_fishing_epics",
        target: RuleCoverageTarget::LiveOracle("clans_economy_endgame::seven_signs_record_item"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "shop.castle_tax",
        group: "economy_shops_wh_trade_craft_manor",
        target: RuleCoverageTarget::LiveOracle("clans_economy_endgame::shop_castle_tax"),
        issue_ref: Some("TON14/L2Solo#359"),
    },
    RuleCoverageEntry {
        rule_id: "shop.price_resolution",
        group: "economy_shops_wh_trade_craft_manor",
        target: RuleCoverageTarget::DataAudit("clans_economy_endgame::item_shop_numeric_audit"),
        issue_ref: Some("TON14/L2Solo#359"),
    },
    RuleCoverageEntry {
        rule_id: "siege.artifacts_and_capture",
        group: "clans_wars_alliances_kh_sieges",
        target: RuleCoverageTarget::LiveOracle("clans_economy_endgame::siege_artifacts_capture"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "siege.headquarters_and_siege_skills",
        group: "clans_wars_alliances_kh_sieges",
        target: RuleCoverageTarget::LiveOracle("clans_economy_endgame::siege_hq_and_skills"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "spawn.corpse_decay",
        group: "mob_ai_geodata_doors",
        target: RuleCoverageTarget::LiveOracle("combat_ai_pets::spawn_corpse_decay"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "spawn.grand_boss_respawn",
        group: "arena_olympiad_ssq_rift_fishing_epics",
        target: RuleCoverageTarget::DataAudit("clans_economy_endgame::grand_boss_catalog_audit"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "spawn.managed_spawns",
        group: "npc_dialogs_town_services",
        target: RuleCoverageTarget::DataAudit("town_npcs::managed_spawns_gap"),
        issue_ref: Some("TON14/L2Solo#355"),
    },
    RuleCoverageEntry {
        rule_id: "summon.pet_cubic",
        group: "pets_summons_cubics",
        target: RuleCoverageTarget::LiveOracle("combat_ai_pets::pet_cubic_lifecycle"),
        issue_ref: Some("TON14/L2Solo#344"),
    },
    RuleCoverageEntry {
        rule_id: "summon.servitor_lifecycle",
        group: "pets_summons_cubics",
        target: RuleCoverageTarget::LiveOracle("combat_ai_pets::servitor_lifecycle"),
        issue_ref: Some("TON14/L2Solo#344"),
    },
    RuleCoverageEntry {
        rule_id: "npc.ai_type_assignment",
        group: "npc_dialogs_town_services",
        target: RuleCoverageTarget::DataAudit("town_npcs::npc_catalogue_audit"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "npc.dynamic_service_npcs",
        group: "npc_dialogs_town_services",
        target: RuleCoverageTarget::LiveOracle("town_npcs::dynamic_service_npcs_gap"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "npc.quest_content_bindings",
        group: "npc_dialogs_town_services",
        target: RuleCoverageTarget::DataAudit("town_npcs::quest_data_integrity_audit"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "npc.skill_binding_integrity",
        group: "npc_dialogs_town_services",
        target: RuleCoverageTarget::DataAudit("town_npcs::npc_catalogue_audit"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "npc.spawn_catalogue_integrity",
        group: "npc_dialogs_town_services",
        target: RuleCoverageTarget::DataAudit("town_npcs::spawn_catalogue_full_gap"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "npc.template_precedence",
        group: "npc_dialogs_town_services",
        target: RuleCoverageTarget::DataAudit("town_npcs::npc_catalogue_audit"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "zone.siege_battlefield",
        group: "clans_wars_alliances_kh_sieges",
        target: RuleCoverageTarget::LeanFsm("formal/c4-spec:C4Spec.Geodata.siegeAreaContains"),
        issue_ref: None,
    },
    // --- not-executed (9) ---
    RuleCoverageEntry {
        rule_id: "content.audit_coverage",
        group: "npc_dialogs_town_services",
        target: RuleCoverageTarget::DataAudit("town_npcs::content_audit_coverage"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "content.cross_reference_integrity",
        group: "npc_dialogs_town_services",
        target: RuleCoverageTarget::DataAudit("town_npcs::content_cross_reference_gap"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "fishing.activity",
        group: "arena_olympiad_ssq_rift_fishing_epics",
        target: RuleCoverageTarget::LiveOracle("clans_economy_endgame::fishing_activity"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "npc.quest_npc_availability",
        group: "npc_dialogs_town_services",
        target: RuleCoverageTarget::DataAudit("town_npcs::quest_npc_availability_gap"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "npc.skill_catalogue_composition",
        group: "npc_dialogs_town_services",
        target: RuleCoverageTarget::DataAudit("town_npcs::npc_catalogue_audit"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "quest.authored_reward_data",
        group: "npc_dialogs_town_services",
        target: RuleCoverageTarget::DataAudit("town_npcs::quest_data_integrity_audit"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "quest.family_runtime_adapters",
        group: "npc_dialogs_town_services",
        target: RuleCoverageTarget::DataAudit("town_npcs::quest_data_integrity_audit"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "quest.registry_activation",
        group: "npc_dialogs_town_services",
        target: RuleCoverageTarget::DataAudit("town_npcs::quest_data_integrity_audit"),
        issue_ref: None,
    },
    RuleCoverageEntry {
        rule_id: "rift.passage_access",
        group: "arena_olympiad_ssq_rift_fishing_epics",
        target: RuleCoverageTarget::LiveOracle("clans_economy_endgame::rift_passage_access"),
        issue_ref: None,
    },
];

/// Summary of verifying every `unsupported` and `not-executed` conformance rule against `RULE_COVERAGE_MATRIX`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleCoverageAuditResult {
    pub ok: bool,
    pub total_non_pass: usize,
    pub covered: usize,
    pub uncovered_rules: Vec<String>,
    pub duplicate_matrix_entries: Vec<String>,
    pub stale_matrix_entries: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub promoted_matrix_entries: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_matrix_entries: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_lean_targets: Vec<String>,
    pub by_pillar: BTreeMap<String, usize>,
}

/// Verifies every `LeanFsm("formal/c4-spec:<Namespace>.<decl>")` entry in [`RULE_COVERAGE_MATRIX`]
/// resolves to a real declaration in a `.lean` file under `formal/c4-spec/`.
pub fn verify_lean_targets_on_disk(repo_root: &Path) -> Vec<String> {
    let spec_root = repo_root.join("formal").join("c4-spec");
    let mut file_cache: HashMap<String, Option<String>> = HashMap::new();
    let mut missing = Vec::new();
    for entry in RULE_COVERAGE_MATRIX {
        let RuleCoverageTarget::LeanFsm(spec_ref) = entry.target else {
            continue;
        };
        let Some(fqn) = spec_ref.strip_prefix("formal/c4-spec:") else {
            missing.push(format!("{}: unexpected LeanFsm prefix '{spec_ref}'", entry.rule_id));
            continue;
        };
        let Some((namespace, decl)) = fqn.rsplit_once('.') else {
            missing.push(format!("{}: invalid Lean FQN '{fqn}'", entry.rule_id));
            continue;
        };
        let rel = format!("{}.lean", namespace.replace('.', "/"));
        let content_opt = file_cache
            .entry(rel.clone())
            .or_insert_with(|| fs::read_to_string(spec_root.join(&rel)).ok());
        let Some(content) = content_opt else {
            missing.push(format!("{}: missing Lean file formal/c4-spec/{rel}", entry.rule_id));
            continue;
        };
        let has_ns = content
            .lines()
            .any(|l| l.trim() == format!("namespace {namespace}"));
        let has_decl = content.lines().any(|l| {
            let t = l.trim_start();
            for kw in ["def ", "theorem ", "structure ", "inductive ", "abbrev "] {
                if let Some(rest) = t.strip_prefix(kw) {
                    let name: String = rest
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '\'')
                        .collect();
                    if name == decl {
                        return true;
                    }
                }
            }
            false
        });
        if !has_ns || !has_decl {
            missing.push(format!(
                "{}: declaration '{fqn}' not found in formal/c4-spec/{rel}",
                entry.rule_id
            ));
        }
    }
    missing.sort();
    missing
}

/// Cross-checks `conformance-report.json` non-pass rules against [`RULE_COVERAGE_MATRIX`].
pub fn check_rule_coverage(conformance: &ConformanceReportResult) -> RuleCoverageAuditResult {
    let mut seen: HashSet<&'static str> = HashSet::new();
    let mut duplicate_matrix_entries = Vec::new();
    let mut map: HashMap<&'static str, &'static RuleCoverageEntry> = HashMap::new();
    for entry in RULE_COVERAGE_MATRIX {
        if !seen.insert(entry.rule_id) {
            duplicate_matrix_entries.push(entry.rule_id.to_string());
        } else {
            map.insert(entry.rule_id, entry);
        }
    }
    duplicate_matrix_entries.sort();

    let mut non_pass: Vec<&str> = conformance
        .unsupported_rules
        .iter()
        .chain(conformance.not_executed_rules.iter())
        .map(String::as_str)
        .collect();
    non_pass.sort_unstable();
    non_pass.dedup();

    let non_pass_set: HashSet<&str> = non_pass.iter().copied().collect();
    let passed_set: HashSet<&str> = conformance.passed_rules.iter().map(String::as_str).collect();
    let failed_set: HashSet<&str> = conformance.failed_rules.iter().map(String::as_str).collect();
    let mut uncovered_rules = Vec::new();
    let mut by_pillar: BTreeMap<String, usize> = BTreeMap::new();
    let mut covered = 0usize;

    for rule_id in &non_pass {
        if let Some(entry) = map.get(rule_id) {
            covered += 1;
            *by_pillar
                .entry(entry.target.kind_str().to_string())
                .or_insert(0) += 1;
        } else {
            uncovered_rules.push((*rule_id).to_string());
        }
    }

    let mut promoted_matrix_entries = Vec::new();
    let mut failed_matrix_entries = Vec::new();
    let mut stale_matrix_entries = Vec::new();
    for &id in map.keys() {
        if non_pass_set.contains(id) {
            continue;
        }
        if passed_set.contains(id) {
            promoted_matrix_entries.push(id.to_string());
        } else if failed_set.contains(id) {
            failed_matrix_entries.push(id.to_string());
        } else {
            stale_matrix_entries.push(id.to_string());
        }
    }
    promoted_matrix_entries.sort();
    failed_matrix_entries.sort();
    stale_matrix_entries.sort();

    let ok = uncovered_rules.is_empty()
        && duplicate_matrix_entries.is_empty()
        && stale_matrix_entries.is_empty();
    RuleCoverageAuditResult {
        ok,
        total_non_pass: non_pass.len(),
        covered,
        uncovered_rules,
        duplicate_matrix_entries,
        stale_matrix_entries,
        promoted_matrix_entries,
        failed_matrix_entries,
        missing_lean_targets: Vec::new(),
        by_pillar,
    }
}

/// Cross-checks `conformance-report.json` non-pass rules AND verifies all `LeanFsm` targets on disk.
pub fn check_rule_coverage_with_root(
    conformance: &ConformanceReportResult,
    repo_root: &Path,
) -> RuleCoverageAuditResult {
    let mut res = check_rule_coverage(conformance);
    let missing = verify_lean_targets_on_disk(repo_root);
    if !missing.is_empty() {
        res.ok = false;
        res.missing_lean_targets = missing;
    }
    res
}

// ---------------------------------------------------------------------------
// Static scan: unwired `pub fn` items in `crates/l2-c4-rules-core/src/`
// ---------------------------------------------------------------------------

/// One Layer-1 core symbol (`pub fn`, `pub const`/`pub static`, or `Type::method`)
/// without a transitive non-test reference in Layer-1 `crates/l2-server/src/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnwiredRuleFn {
    pub crate_name: String,
    pub name: String,
    pub file: String,
    pub line: usize,
    pub called_internally: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub referenced_by: Vec<String>,
}

/// Secondary-guard disclaimer attached to every static wiring report.
pub const STATIC_WIRING_NOTE: &str =
    "Static call-graph wiring is a secondary guard only; it never substitutes for live end-to-end C4 verification.";

/// Result of scanning `crates/l2-c4-rules-core/src/` AND all oracle-referenced
/// `crates/l2-*-core/src/` domain symbols for transitive runtime wiring in Layer-1 `l2-server`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnwiredRulesScanResult {
    pub ok: bool,
    pub total_pub_fns: usize,
    pub wired_count: usize,
    #[serde(default)]
    pub oracle_refs_checked: usize,
    #[serde(default)]
    pub oracle_refs_wired: usize,
    pub unwired: Vec<UnwiredRuleFn>,
    #[serde(default)]
    pub verification_note: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn blank_line_ranges(scrubbed: &str, ranges: &[(usize, usize)]) -> String {
    if ranges.is_empty() {
        return scrubbed.to_string();
    }
    let mut out = String::with_capacity(scrubbed.len());
    for (idx, line) in scrubbed.lines().enumerate() {
        let line_no = idx + 1;
        let in_range = ranges
            .iter()
            .any(|&(start, end)| line_no >= start && line_no <= end);
        if !in_range {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

/// Strips Rust line/block comments, string/char literals, and strictly non-production
/// (`#[cfg(test)]`, `#[cfg(kani)]`, `#[cfg(all(...))]`, `#[test]`, etc.) items from source text.
/// Preserves line numbers for accurate reporting by reusing `crate::ci_guard`'s lexer and
/// non-production range finder.
pub fn strip_rust_comments_strings_and_tests(src: &str) -> String {
    let lexed = crate::ci_guard::lex_rust_source(src);
    let non_prod_ranges = crate::ci_guard::find_non_prod_line_ranges(&lexed.scrubbed);
    blank_line_ranges(&lexed.scrubbed, &non_prod_ranges)
}

/// Strips comments, string/char literals, test/kani items, `#[cfg(feature = "bots")]`,
/// and `#[cfg_attr(not(feature = "bots"), allow(dead_code))]` items from Layer-1 `l2-server` files.
pub fn strip_rust_comments_strings_tests_and_bots(src: &str) -> String {
    let lexed = crate::ci_guard::lex_rust_source(src);
    let non_layer1 = crate::ci_guard::find_non_layer1_line_ranges(src, &lexed.scrubbed);
    blank_line_ranges(&lexed.scrubbed, &non_layer1)
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Skips zero or more leading outer attributes (`#[...]`) on the same line.
fn strip_leading_outer_attrs(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if !s.starts_with("#[") {
            return s;
        }
        let bytes = s.as_bytes();
        let mut depth = 1usize;
        let mut idx = 2usize;
        while idx < bytes.len() && depth > 0 {
            match bytes[idx] {
                b'[' => depth += 1,
                b']' => depth -= 1,
                _ => {}
            }
            idx += 1;
        }
        if depth != 0 {
            return s;
        }
        s = &s[idx..];
    }
}

fn strip_leading_vis(s: &str) -> &str {
    let trimmed = s.trim_start();
    if let Some(rest) = trimmed.strip_prefix("pub") {
        let after_pub = rest.trim_start();
        if after_pub.starts_with('(') {
            if let Some(close) = after_pub.find(')') {
                return after_pub[close + 1..].trim_start();
            }
            return trimmed;
        }
        if after_pub.len() < rest.len() {
            return after_pub;
        }
    }
    trimmed
}

fn parse_inline_mod_name(trimmed: &str) -> Option<String> {
    let s = strip_leading_vis(strip_leading_outer_attrs(trimmed));
    let rest = s.strip_prefix("mod ")?.trim_start();
    let name: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    if name.is_empty() || rest[name.len()..].trim_start().starts_with(';') {
        None
    } else {
        Some(name)
    }
}

fn file_mod_path(src_dir: &Path, path: &Path) -> String {
    let Ok(rel) = path.strip_prefix(src_dir) else {
        return String::new();
    };
    let mut parts: Vec<String> = Vec::new();
    for comp in rel.components() {
        let s = comp.as_os_str().to_string_lossy();
        parts.push(s.into_owned());
    }
    let Some(last) = parts.pop() else {
        return String::new();
    };
    let stem = last.strip_suffix(".rs").unwrap_or(&last);
    if !matches!(stem, "lib" | "main" | "mod") {
        parts.push(stem.to_string());
    }
    parts.join("::")
}

fn join_mod_path(base: &str, seg: &str) -> String {
    if base.is_empty() {
        seg.to_string()
    } else if seg.is_empty() {
        base.to_string()
    } else {
        format!("{base}::{seg}")
    }
}

fn current_mod_path(base_mod: &str, mod_stack: &[(usize, String)]) -> String {
    let mut acc = base_mod.to_string();
    for (_, seg) in mod_stack {
        acc = join_mod_path(&acc, seg);
    }
    acc
}

fn resolve_relative_mod(current_mod: &str, rel_path: &str) -> String {
    let p = rel_path.trim();
    if let Some(rest) = p.strip_prefix("crate::") {
        return rest.to_string();
    }
    if p == "crate" {
        return String::new();
    }
    if let Some(rest) = p.strip_prefix("self::") {
        return join_mod_path(current_mod, rest);
    }
    if p == "self" {
        return current_mod.to_string();
    }
    let mut base_segs: Vec<&str> = if current_mod.is_empty() {
        Vec::new()
    } else {
        current_mod.split("::").collect()
    };
    let mut cur = p;
    while let Some(rest) = cur.strip_prefix("super::") {
        base_segs.pop();
        cur = rest;
    }
    if cur == "super" {
        base_segs.pop();
        return base_segs.join("::");
    }
    if base_segs.len() == current_mod.split("::").filter(|s| !s.is_empty()).count()
        && !cur.is_empty()
    {
        return join_mod_path(current_mod, cur);
    }
    join_mod_path(&base_segs.join("::"), cur)
}

fn count_ident_occurrences(haystack: &str, ident: &str) -> usize {
    let h = haystack.as_bytes();
    let n = ident.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return 0;
    }
    let mut count = 0usize;
    let mut start = 0usize;
    while let Some(rel) = haystack[start..].find(ident) {
        let idx = start + rel;
        let end = idx + n.len();
        let before_ok = idx == 0 || !is_ident_byte(h[idx - 1]);
        let after_ok = end == h.len() || !is_ident_byte(h[end]);
        if before_ok && after_ok {
            count += 1;
        }
        start = end;
    }
    count
}

fn extract_pub_fns_in_mod(cleaned: &str, base_mod: &str) -> Vec<(String, usize)> {
    // Only extract free module-level `pub fn` items (including inline `mod` blocks and same-line
    // attributes like `#[inline] pub fn`), excluding inherent/trait `impl` methods.
    let mut out = Vec::new();
    let mut brace_depth = 0usize;
    let mut impl_depths: Vec<usize> = Vec::new();
    let mut mod_stack: Vec<(usize, String)> = Vec::new();
    let mut pending_impl = false;
    let mut pending_mod: Option<String> = None;

    for (idx, line) in cleaned.lines().enumerate() {
        let trimmed = strip_leading_outer_attrs(line);
        let in_impl = !impl_depths.is_empty();

        if !in_impl && (trimmed.starts_with("impl ") || trimmed.starts_with("impl<")) {
            pending_impl = true;
        } else if !in_impl && pending_mod.is_none() {
            if let Some(mname) = parse_inline_mod_name(trimmed) {
                pending_mod = Some(mname);
            }
        }

        let at_mod_depth = !in_impl && brace_depth == mod_stack.last().map_or(0, |(d, _)| *d);
        if at_mod_depth {
            let after_pub = if let Some(rest) = trimmed.strip_prefix("pub const fn ") {
                Some(rest)
            } else if let Some(rest) = trimmed.strip_prefix("pub async fn ") {
                Some(rest)
            } else {
                trimmed.strip_prefix("pub fn ")
            };
            if let Some(rest) = after_pub {
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if !name.is_empty() {
                    let mod_path = current_mod_path(base_mod, &mod_stack);
                    out.push((join_mod_path(&mod_path, &name), idx + 1));
                }
            }
        }

        for ch in line.chars() {
            match ch {
                '{' => {
                    brace_depth += 1;
                    if pending_impl {
                        impl_depths.push(brace_depth);
                        pending_impl = false;
                    } else if let Some(mname) = pending_mod.take() {
                        mod_stack.push((brace_depth, mname));
                    }
                }
                '}' => {
                    if impl_depths.last() == Some(&brace_depth) {
                        impl_depths.pop();
                    }
                    if mod_stack.last().is_some_and(|(d, _)| *d == brace_depth) {
                        mod_stack.pop();
                    }
                    brace_depth = brace_depth.saturating_sub(1);
                }
                ';' => {
                    if pending_impl {
                        pending_impl = false;
                    }
                    if pending_mod.is_some() {
                        pending_mod = None;
                    }
                }
                _ => {}
            }
        }
    }
    out
}

fn collect_rs_files(dir: &Path, skip_test_files: bool, out: &mut Vec<PathBuf>) -> Result<(), String> {
    if !dir.is_dir() {
        return Err(format!("Directory not found: {}", dir.display()));
    }
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("Failed reading {}: {e}", dir.display()))?;
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("Failed reading dir entry in {}: {e}", dir.display()))?;
        paths.push(entry.path());
    }
    paths.sort();
    for path in paths {
        if path.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if skip_test_files && (name == "tests" || name == "bots") {
                continue;
            }
            collect_rs_files(&path, skip_test_files, out)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if skip_test_files
                && (name.ends_with("_tests.rs")
                    || name.ends_with("_test.rs")
                    || name == "tests.rs")
            {
                continue;
            }
            out.push(path);
        }
    }
    Ok(())
}

fn scan_use_stmt_end(bytes: &[u8], start: usize) -> usize {
    let mut depth = 0usize;
    let mut end = start;
    while end < bytes.len() {
        match bytes[end] {
            b'{' => depth += 1,
            b'}' if depth == 0 => break,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    let mut look = end + 1;
                    while look < bytes.len() && bytes[look].is_ascii_whitespace() {
                        look += 1;
                    }
                    if look >= bytes.len() || bytes[look] != b';' {
                        return end;
                    }
                    return look;
                }
            }
            b';' => break,
            _ => {}
        }
        end += 1;
    }
    end
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct UseItem {
    orig_path: String,
    local: String,
    is_mod_alias: bool,
}

fn is_mod_like_ident(ident: &str) -> bool {
    !ident.is_empty()
        && ident != "self"
        && ident != "*"
        && ident.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && !ident.chars().any(|c| c.is_ascii_uppercase())
}

fn parse_use_tree_items(
    prefix: &str,
    tree: &str,
    out: &mut Vec<UseItem>,
    glob_prefixes: &mut Vec<String>,
) {
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut parts = Vec::new();
    for (idx, ch) in tree.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(tree[start..idx].trim());
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = tree[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    for part in parts {
        if part.is_empty() {
            continue;
        }
        if let Some(brace_open) = part.find('{') {
            let mut sub_depth = 0usize;
            let mut matching_close = None;
            for (rel, ch) in part[brace_open..].char_indices() {
                match ch {
                    '{' => sub_depth += 1,
                    '}' => {
                        sub_depth -= 1;
                        if sub_depth == 0 {
                            matching_close = Some(brace_open + rel);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if let Some(brace_close) = matching_close {
                let raw_pfx = part[..brace_open].trim().trim_end_matches(':').trim();
                let sub_pfx = raw_pfx.rsplit('}').next().unwrap_or(raw_pfx).trim();
                let next_prefix = join_mod_path(prefix, sub_pfx);
                let inner = &part[brace_open + 1..brace_close];
                parse_use_tree_items(&next_prefix, inner, out, glob_prefixes);
            }
            continue;
        }
        if let Some((orig, alias)) = part.split_once(" as ") {
            let orig_trimmed = orig.trim().trim_end_matches(':').trim();
            let orig_leaf = orig_trimmed.rsplit("::").next().unwrap_or("").trim();
            let alias_ident = alias.trim();
            if !orig_leaf.is_empty() && !alias_ident.is_empty() {
                let full_orig = if orig_trimmed == "self" {
                    prefix.to_string()
                } else {
                    join_mod_path(prefix, orig_trimmed)
                };
                let is_mod_alias = alias_ident != "_"
                    && (orig_leaf == "self" || is_mod_like_ident(orig_leaf));
                out.push(UseItem {
                    orig_path: full_orig,
                    local: alias_ident.to_string(),
                    is_mod_alias,
                });
            }
        } else {
            let cleaned_part = part.trim().trim_end_matches(':').trim();
            if cleaned_part == "*" {
                glob_prefixes.push(prefix.to_string());
                continue;
            }
            if let Some(sub_glob) = cleaned_part.strip_suffix("::*") {
                glob_prefixes.push(join_mod_path(prefix, sub_glob));
                continue;
            }
            if cleaned_part == "self" {
                let mod_leaf = prefix.rsplit("::").next().unwrap_or("").trim();
                if is_mod_like_ident(mod_leaf) {
                    out.push(UseItem {
                        orig_path: prefix.to_string(),
                        local: mod_leaf.to_string(),
                        is_mod_alias: true,
                    });
                }
                continue;
            }
            let leaf = cleaned_part.rsplit("::").next().unwrap_or("").trim();
            if !leaf.is_empty() && leaf != "self" && leaf != "*" {
                out.push(UseItem {
                    orig_path: join_mod_path(prefix, cleaned_part),
                    local: leaf.to_string(),
                    is_mod_alias: is_mod_like_ident(leaf),
                });
            }
        }
    }
}

#[derive(Default)]
struct CrateRefs {
    called_fns: HashSet<String>,
    ident_refs: HashSet<String>,
    type_refs: HashSet<String>,
    assoc_calls: HashSet<String>,
    glob_prefixes: Vec<String>,
    non_use_code: String,
}

fn is_call_site_tail(tail: &str) -> bool {
    let t = tail.trim_start();
    t.starts_with('(') || t.starts_with("::<")
}

fn is_type_like_ident(ident: &str) -> bool {
    ident
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_uppercase())
}

/// Extracts all `crate_name` item references from one stripped source file,
/// preserving submodule paths, tracking qualified `Type::assoc_fn()` calls,
/// and distinguishing actual function call sites (`(` / `::<`) from bare
/// non-call dead references (`let _ = fn_name;`, `let _ = (fn1, fn2);`).
fn extract_crate_refs(cleaned: &str, crate_name: &str) -> CrateRefs {
    let prefix = format!("{crate_name}::");
    let mut non_use_code = String::with_capacity(cleaned.len());
    let mut imported_items: Vec<UseItem> = Vec::new();
    let mut glob_prefixes: Vec<String> = Vec::new();

    let bytes = cleaned.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        let at_word_start = i == 0 || !is_ident_byte(bytes[i - 1]);
        if at_word_start && cleaned[i..].starts_with("use") {
            let after_use = i + 3;
            if after_use < len && bytes[after_use].is_ascii_whitespace() {
                let end = scan_use_stmt_end(bytes, after_use);
                let stmt_raw = &cleaned[after_use..end];
                let stmt: String = stmt_raw.split_whitespace().collect::<Vec<_>>().join(" ");
                let stmt = stmt.replace(" :: ", "::").replace(":: ", "::").replace(" ::", "::");
                if let Some(rest) = stmt.strip_prefix(&prefix) {
                    parse_use_tree_items("", rest, &mut imported_items, &mut glob_prefixes);
                }
                for b in &bytes[i..end.min(len)] {
                    if *b == b'\n' {
                        non_use_code.push('\n');
                    } else {
                        non_use_code.push(' ');
                    }
                }
                i = (end + 1).min(len);
                continue;
            }
        }
        let ch = cleaned[i..].chars().next().unwrap_or(' ');
        non_use_code.push(ch);
        i += ch.len_utf8();
    }

    let mut refs = CrateRefs {
        glob_prefixes,
        ..CrateRefs::default()
    };
    // Map module alias prefix -> crate-relative module path.
    let mut prefixes: Vec<(String, String)> = vec![(prefix.clone(), String::new())];
    for item in &imported_items {
        if item.local == "_" {
            continue;
        }
        if count_ident_occurrences(&non_use_code, &item.local) == 0 {
            continue;
        }
        if !item.orig_path.is_empty() && item.orig_path != "self" {
            refs.ident_refs.insert(item.orig_path.clone());
            if has_free_call(&non_use_code, &item.local) {
                refs.called_fns.insert(item.orig_path.clone());
            }
            let leaf = item.orig_path.rsplit("::").next().unwrap_or(&item.orig_path);
            if is_type_like_ident(leaf) {
                refs.type_refs.insert(item.orig_path.clone());
                // Capture `<LocalType>::assoc_fn(` calls directly.
                let t_pfx = format!("{}::", item.local);
                let nc_bytes = non_use_code.as_bytes();
                let mut pos = 0usize;
                while let Some(rel) = non_use_code[pos..].find(&t_pfx) {
                    let idx = pos + rel;
                    let before_ok = idx == 0
                        || (!is_ident_byte(nc_bytes[idx - 1]) && nc_bytes[idx - 1] != b':');
                    pos = idx + t_pfx.len();
                    if !before_ok {
                        continue;
                    }
                    let m_start = pos;
                    while pos < nc_bytes.len() && is_ident_byte(nc_bytes[pos]) {
                        pos += 1;
                    }
                    if pos > m_start && is_call_site_tail(&non_use_code[pos..]) {
                        let method = &non_use_code[m_start..pos];
                        refs.assoc_calls
                            .insert(format!("{}::{method}", item.orig_path));
                    }
                }
            }
        }
        if item.is_mod_alias && non_use_code.contains(&format!("{}::", item.local)) {
            let alias_pfx = format!("{}::", item.local);
            if !prefixes.iter().any(|(p, _)| p == &alias_pfx) {
                prefixes.push((alias_pfx, item.orig_path.clone()));
            }
        }
    }

    // Walk direct `<crate_name>::...` and `<mod_alias>::...` qualified paths in non-`use` code.
    let nc_bytes = non_use_code.as_bytes();
    for (pfx, mod_base) in &prefixes {
        let mut search_from = 0usize;
        while let Some(rel) = non_use_code[search_from..].find(pfx.as_str()) {
            let idx = search_from + rel;
            let before_ok = idx == 0
                || (!is_ident_byte(nc_bytes[idx - 1]) && nc_bytes[idx - 1] != b':');
            search_from = idx + pfx.len();
            if !before_ok {
                continue;
            }
            let mut cur = idx + pfx.len();
            let mut segs: Vec<&str> = Vec::new();
            loop {
                let ident_start = cur;
                while cur < nc_bytes.len() && is_ident_byte(nc_bytes[cur]) {
                    cur += 1;
                }
                if cur == ident_start {
                    break;
                }
                segs.push(&non_use_code[ident_start..cur]);
                if non_use_code[cur..].starts_with("::")
                    && !non_use_code[cur..].starts_with("::<")
                {
                    cur += 2;
                } else {
                    break;
                }
            }
            if !segs.is_empty() {
                let rel_path = join_mod_path(mod_base, &segs.join("::"));
                let is_call = is_call_site_tail(&non_use_code[cur..]);
                refs.ident_refs.insert(rel_path.clone());
                if is_call {
                    refs.called_fns.insert(rel_path.clone());
                }
                if let Some(&last) = segs.last()
                    && is_type_like_ident(last)
                {
                    refs.type_refs.insert(rel_path);
                }
                if segs.len() >= 2 {
                    let penult = segs[segs.len() - 2];
                    let last = segs[segs.len() - 1];
                    if is_type_like_ident(penult) {
                        let type_rel = join_mod_path(mod_base, &segs[..segs.len() - 1].join("::"));
                        if is_call {
                            refs.assoc_calls.insert(format!("{type_rel}::{last}"));
                        }
                        refs.type_refs.insert(type_rel);
                    }
                }
            }
            search_from = cur.max(idx + pfx.len());
        }
    }

    refs.non_use_code = non_use_code;
    refs
}

/// Returns the subset of `symbols` from `crate_name` that are actually used in non-`use`,
/// non-test, non-bot Layer 1 `crates/l2-server/src/` code (excluding `game_server/bots/`).
/// Free functions require call-site syntax (`(` or `::<`), whereas constants, statics, and
/// types may match via non-`use` identifier/type references.
pub fn layer1_server_uses_crate_symbols(
    repo_root: &Path,
    crate_name: &str,
    symbols: &[&str],
) -> Result<HashSet<String>, String> {
    let server_dir = repo_root.join("crates").join("l2-server").join("src");
    let mut server_files = Vec::new();
    collect_rs_files(&server_dir, true, &mut server_files)?;

    // Classify requested symbols as free functions vs constants/statics/types from the target crate.
    let target_src = repo_root
        .join("crates")
        .join(crate_name.replace('_', "-"))
        .join("src");
    let mut free_fn_leaves: HashSet<String> = HashSet::new();
    let mut const_leaves: HashSet<String> = HashSet::new();
    let has_target_src = target_src.is_dir();
    if has_target_src {
        let mut target_files = Vec::new();
        collect_rs_files(&target_src, true, &mut target_files)?;
        for path in &target_files {
            let raw = fs::read_to_string(path)
                .map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
            let cleaned = strip_rust_comments_strings_and_tests(&raw);
            let mod_path = file_mod_path(&target_src, path);
            for fdef in extract_fn_defs_with_bodies_in_mod(&cleaned, &mod_path) {
                if fdef.impl_ty.is_none() {
                    let (_, leaf) = split_mod_and_leaf(&fdef.name);
                    free_fn_leaves.insert(leaf.to_string());
                }
            }
            for (cname, _, _) in extract_pub_consts_in_mod(&cleaned, &mod_path) {
                let (_, leaf) = split_mod_and_leaf(&cname);
                const_leaves.insert(leaf.to_string());
            }
        }
    }

    let mut used = HashSet::new();
    for path in &server_files {
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
        let cleaned = strip_rust_comments_strings_tests_and_bots(&raw);
        let refs = extract_crate_refs(&cleaned, crate_name);
        let has_glob = !refs.glob_prefixes.is_empty();
        for &sym in symbols {
            if used.contains(sym) {
                continue;
            }
            let requires_call = if has_target_src {
                free_fn_leaves.contains(sym) && !const_leaves.contains(sym)
            } else {
                sym.chars()
                    .next()
                    .is_some_and(|c| !c.is_ascii_uppercase())
            };
            let matched = if requires_call {
                refs.called_fns.contains(sym)
                    || refs
                        .called_fns
                        .iter()
                        .any(|s| s.rsplit("::").next() == Some(sym))
                    || (has_glob && has_free_call(&refs.non_use_code, sym))
            } else {
                refs.ident_refs.contains(sym)
                    || refs
                        .ident_refs
                        .iter()
                        .any(|s| s.rsplit("::").next() == Some(sym))
                    || refs.type_refs.contains(sym)
                    || refs
                        .type_refs
                        .iter()
                        .any(|s| s.rsplit("::").next() == Some(sym))
                    || refs.called_fns.contains(sym)
                    || refs
                        .called_fns
                        .iter()
                        .any(|s| s.rsplit("::").next() == Some(sym))
                    || (has_glob && count_ident_occurrences(&refs.non_use_code, sym) > 0)
            };
            if matched {
                used.insert(sym.to_string());
            }
        }
        if used.len() == symbols.len() {
            break;
        }
    }
    Ok(used)
}

/// Discovers Layer-1 workspace crates under `<repo_root>/crates/*`, excluding
/// `l2-server`, `l2-c4-conformance`, `l2-base-c4-verifier`, and all 13 `BOT_CRATES`.
fn discover_layer1_core_crates(repo_root: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let crates_dir = repo_root.join("crates");
    let entries = fs::read_dir(&crates_dir)
        .map_err(|e| format!("Failed reading {}: {e}", crates_dir.display()))?;
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("Failed reading dir entry in {}: {e}", crates_dir.display()))?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(dir_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if matches!(dir_name, "l2-server" | "l2-c4-conformance" | "l2-base-c4-verifier")
            || crate::checker::BOT_CRATES.contains(&dir_name)
        {
            continue;
        }
        let src_dir = path.join("src");
        if src_dir.is_dir() {
            out.push((dir_name.replace('-', "_"), src_dir));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Extracts BOTH cross-crate and intra-crate `pub use ...;` re-exports from a stripped file.
/// Returns `(explicit_edges, glob_edges)` where:
/// - `explicit_edges`: `(exported_mod_key, target_crate, target_key)`
/// - `glob_edges`: `(exported_mod_prefix, target_crate, target_mod_prefix)`
fn extract_pub_use_reexports(
    cleaned: &str,
    current_crate: &str,
    base_mod: &str,
    known_crates: &HashSet<String>,
) -> (Vec<(String, String, String)>, Vec<(String, String, String)>) {
    let mut explicit = Vec::new();
    let mut globs = Vec::new();
    let mut brace_depth = 0usize;
    let mut mod_stack: Vec<(usize, String)> = Vec::new();
    let mut pending_mod: Option<String> = None;

    let bytes = cleaned.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        if b == b'{' {
            brace_depth += 1;
            if let Some(mname) = pending_mod.take() {
                mod_stack.push((brace_depth, mname));
            }
            i += 1;
            continue;
        }
        if b == b'}' {
            if mod_stack.last().is_some_and(|(d, _)| *d == brace_depth) {
                mod_stack.pop();
            }
            brace_depth = brace_depth.saturating_sub(1);
            i += 1;
            continue;
        }
        let at_word_start = i == 0 || !is_ident_byte(bytes[i - 1]);
        if at_word_start && cleaned[i..].starts_with("mod") && i + 3 < len && bytes[i + 3].is_ascii_whitespace() {
            let mut cur = i + 3;
            while cur < len && bytes[cur].is_ascii_whitespace() {
                cur += 1;
            }
            let ns = cur;
            while cur < len && is_ident_byte(bytes[cur]) {
                cur += 1;
            }
            if cur > ns {
                pending_mod = Some(cleaned[ns..cur].to_string());
            }
            i = cur;
            continue;
        }
        if b == b';' {
            pending_mod = None;
            i += 1;
            continue;
        }
        if at_word_start && cleaned[i..].starts_with("pub") {
            let mut cur = i + 3;
            while cur < len && bytes[cur].is_ascii_whitespace() {
                cur += 1;
            }
            if cleaned[cur..].starts_with("use")
                && cur + 3 < len
                && bytes[cur + 3].is_ascii_whitespace()
            {
                let after_use = cur + 3;
                let end = scan_use_stmt_end(bytes, after_use);
                let stmt_raw = &cleaned[after_use..end];
                let stmt: String = stmt_raw.split_whitespace().collect::<Vec<_>>().join(" ");
                let stmt = stmt.replace(" :: ", "::").replace(":: ", "::").replace(" ::", "::");
                let cur_mod = current_mod_path(base_mod, &mod_stack);
                if let Some((head, rest)) = stmt.split_once("::") {
                    let head_ident = head.trim();
                    let (target_crate, target_base, rel_rest) = if known_crates.contains(head_ident) {
                        (head_ident.to_string(), String::new(), rest)
                    } else if head_ident == "crate" {
                        (current_crate.to_string(), String::new(), rest)
                    } else if head_ident == "self" {
                        (current_crate.to_string(), cur_mod.clone(), rest)
                    } else if head_ident == "super" {
                        (
                            current_crate.to_string(),
                            resolve_relative_mod(&cur_mod, "super"),
                            rest,
                        )
                    } else {
                        (current_crate.to_string(), join_mod_path(&cur_mod, head_ident), rest)
                    };
                    let mut items = Vec::new();
                    let mut glob_pfxs = Vec::new();
                    parse_use_tree_items(&target_base, rel_rest, &mut items, &mut glob_pfxs);
                    for g in glob_pfxs {
                        globs.push((cur_mod.clone(), target_crate.clone(), g));
                    }
                    for item in items {
                        if item.orig_path != "self" && item.local != "_" {
                            explicit.push((
                                join_mod_path(&cur_mod, &item.local),
                                target_crate.clone(),
                                item.orig_path,
                            ));
                        }
                    }
                }
                i = (end + 1).min(len);
                continue;
            }
        }
        let ch = cleaned[i..].chars().next().unwrap_or(' ');
        i += ch.len_utf8();
    }
    (explicit, globs)
}

/// Extracted core function definition with signature and body text.
struct CoreFnDef {
    name: String,
    sig: String,
    body: String,
    impl_ty: Option<String>,
}

/// Extracts `CoreFnDef` definitions (including parameter/return signatures) from a stripped Rust source file.
fn extract_fn_defs_with_bodies_in_mod(
    cleaned: &str,
    base_mod: &str,
) -> Vec<CoreFnDef> {
    struct PendingFn {
        name: String,
        impl_ty: Option<String>,
        body_depth: usize,
        sig: String,
        body: String,
        in_body: bool,
        sig_bracket_depth: usize,
    }

    let mut out = Vec::new();
    let lines: Vec<&str> = cleaned.lines().collect();
    let mut brace_depth = 0usize;
    let mut impl_stack: Vec<(usize, Option<String>)> = Vec::new();
    let mut mod_stack: Vec<(usize, String)> = Vec::new();
    let mut pending_impl: Option<Option<String>> = None;
    let mut pending_mod: Option<String> = None;
    let mut pending_fn: Option<PendingFn> = None;

    fn strip_fn_prefix(trimmed: &str) -> Option<&str> {
        let mut s = strip_leading_vis(strip_leading_outer_attrs(trimmed));
        for kw in ["const ", "async ", "unsafe ", "extern \"C\" "] {
            if let Some(rest) = s.strip_prefix(kw) {
                s = rest.trim_start();
            }
        }
        s.strip_prefix("fn ")
    }

    fn parse_impl_type(trimmed: &str) -> Option<String> {
        let rest = if let Some(r) = trimmed.strip_prefix("impl<") {
            let mut d = 1usize;
            let mut pos = None;
            for (idx, ch) in r.char_indices() {
                match ch {
                    '<' => d += 1,
                    '>' => {
                        d -= 1;
                        if d == 0 {
                            pos = Some(idx + 1);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            r.get(pos?..)?
        } else {
            trimmed.strip_prefix("impl ")?
        };
        let rest = rest.trim_start();
        let target = if let Some((_, after_for)) = rest.split_once(" for ") {
            after_for.trim_start()
        } else {
            rest
        };
        let ty: String = target
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != ':')
            .next()
            .unwrap_or("")
            .rsplit("::")
            .next()
            .unwrap_or("")
            .to_string();
        (!ty.is_empty()).then_some(ty)
    }

    for line in lines {
        let trimmed = strip_leading_outer_attrs(line);
        let in_fn_body = pending_fn.as_ref().is_some_and(|p| p.in_body);

        if !in_fn_body && impl_stack.is_empty() {
            if trimmed.starts_with("impl ") || trimmed.starts_with("impl<") {
                pending_impl = Some(parse_impl_type(trimmed));
            } else if pending_mod.is_none()
                && let Some(mname) = parse_inline_mod_name(trimmed)
            {
                pending_mod = Some(mname);
            }
        }
        if pending_fn.is_none() {
            let cur_mod = current_mod_path(base_mod, &mod_stack);
            let impl_ty = impl_stack
                .last()
                .and_then(|(_, t)| t.as_ref())
                .map(|ty| join_mod_path(&cur_mod, ty));
            let mod_depth = mod_stack.last().map_or(0, |(d, _)| *d);
            let at_item_depth = (impl_stack.is_empty() && brace_depth == mod_depth)
                || impl_stack.last().is_some_and(|(d, _)| *d == brace_depth);
            if at_item_depth
                && let Some(rest) = strip_fn_prefix(trimmed)
            {
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if !name.is_empty() {
                    let key_name = if impl_ty.is_some() {
                        name
                    } else {
                        join_mod_path(&cur_mod, &name)
                    };
                    pending_fn = Some(PendingFn {
                        name: key_name,
                        impl_ty,
                        body_depth: brace_depth,
                        sig: String::new(),
                        body: String::new(),
                        in_body: false,
                        sig_bracket_depth: 0,
                    });
                }
            }
        }

        for ch in line.chars() {
            match ch {
                '{' => {
                    brace_depth += 1;
                    if let Some(ty) = pending_impl.take() {
                        impl_stack.push((brace_depth, ty));
                    } else if let Some(mname) = pending_mod.take() {
                        mod_stack.push((brace_depth, mname));
                    } else if let Some(ref mut pf) = pending_fn {
                        if !pf.in_body {
                            pf.body_depth = brace_depth;
                            pf.in_body = true;
                        } else {
                            pf.body.push(ch);
                        }
                    }
                }
                '}' => {
                    if impl_stack.last().is_some_and(|(d, _)| *d == brace_depth) {
                        impl_stack.pop();
                    }
                    if mod_stack.last().is_some_and(|(d, _)| *d == brace_depth) {
                        mod_stack.pop();
                    }
                    if let Some(ref mut pf) = pending_fn {
                        if pf.in_body && brace_depth == pf.body_depth {
                            if let Some(done) = pending_fn.take() {
                                out.push(CoreFnDef {
                                    name: done.name,
                                    sig: done.sig,
                                    body: done.body,
                                    impl_ty: done.impl_ty,
                                });
                            }
                        } else if pf.in_body {
                            pf.body.push(ch);
                        }
                    }
                    brace_depth = brace_depth.saturating_sub(1);
                }
                ';' => {
                    if pending_impl.is_some() {
                        pending_impl = None;
                    }
                    if pending_mod.is_some() {
                        pending_mod = None;
                    }
                    if pending_fn
                        .as_ref()
                        .is_some_and(|p| !p.in_body && p.sig_bracket_depth == 0)
                    {
                        pending_fn = None;
                    } else if let Some(ref mut pf) = pending_fn {
                        if pf.in_body {
                            pf.body.push(ch);
                        } else {
                            pf.sig.push(ch);
                        }
                    }
                }
                '[' => {
                    if let Some(ref mut pf) = pending_fn {
                        if pf.in_body {
                            pf.body.push(ch);
                        } else {
                            pf.sig_bracket_depth += 1;
                            pf.sig.push(ch);
                        }
                    }
                }
                ']' => {
                    if let Some(ref mut pf) = pending_fn {
                        if pf.in_body {
                            pf.body.push(ch);
                        } else {
                            pf.sig_bracket_depth = pf.sig_bracket_depth.saturating_sub(1);
                            pf.sig.push(ch);
                        }
                    }
                }
                _ => {
                    if let Some(ref mut pf) = pending_fn {
                        if pf.in_body {
                            pf.body.push(ch);
                        } else {
                            pf.sig.push(ch);
                        }
                    }
                }
            }
        }
        if let Some(ref mut pf) = pending_fn {
            if pf.in_body {
                pf.body.push('\n');
            } else {
                pf.sig.push('\n');
            }
        }
    }
    out
}

/// Returns `true` if `ident` appears as a free-function call (`ident(` or `ident::<`) in `code`,
/// ignoring member accesses (`.ident(`), local variables, fields, and parameter names.
fn has_free_call(code: &str, ident: &str) -> bool {
    let b = code.as_bytes();
    let n = ident.as_bytes();
    if n.is_empty() || n.len() > b.len() {
        return false;
    }
    let mut start = 0usize;
    while let Some(rel) = code[start..].find(ident) {
        let idx = start + rel;
        let end = idx + n.len();
        let before_ok = idx == 0 || (!is_ident_byte(b[idx - 1]) && b[idx - 1] != b'.');
        let after_ok = end == b.len() || !is_ident_byte(b[end]);
        if before_ok && after_ok {
            let tail = code[end..].trim_start();
            if tail.starts_with('(') || tail.starts_with("::<") {
                return true;
            }
        }
        start = end;
    }
    false
}

/// Extracts all full `use <dep>::...;` statements (including multi-line brace trees) from `cleaned`.
fn extract_dep_use_stmts(cleaned: &str, dep: &str) -> String {
    let prefix = format!("{dep}::");
    let bytes = cleaned.as_bytes();
    let len = bytes.len();
    let mut out = String::new();
    let mut i = 0usize;
    while i < len {
        let at_word_start = i == 0 || !is_ident_byte(bytes[i - 1]);
        if at_word_start && cleaned[i..].starts_with("use") {
            let after_use = i + 3;
            if after_use < len && bytes[after_use].is_ascii_whitespace() {
                let end = scan_use_stmt_end(bytes, after_use);
                let stmt_raw = &cleaned[after_use..end];
                let norm = stmt_raw
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .replace(" :: ", "::")
                    .replace(":: ", "::")
                    .replace(" ::", "::");
                if norm.starts_with(&prefix) {
                    out.push_str("use ");
                    out.push_str(stmt_raw);
                    out.push_str(";\n");
                }
                i = (end + 1).min(len);
                continue;
            }
        }
        let ch = cleaned[i..].chars().next().unwrap_or(' ');
        i += ch.len_utf8();
    }
    out
}

fn fn_node_key(fn_name: &str, impl_ty: Option<&str>) -> String {
    match impl_ty {
        Some(ty) => format!("{ty}::{fn_name}"),
        None => fn_name.to_string(),
    }
}

/// Returns `true` if `ident` appears as a method/associated call (`.ident(` or `::ident(`) in `code`.
fn has_method_or_assoc_call(code: &str, ident: &str) -> bool {
    let b = code.as_bytes();
    let n = ident.as_bytes();
    if n.is_empty() || n.len() > b.len() {
        return false;
    }
    let mut start = 0usize;
    while let Some(rel) = code[start..].find(ident) {
        let idx = start + rel;
        let end = idx + n.len();
        let after_ok = end == b.len() || !is_ident_byte(b[end]);
        let before_dot = idx > 0 && b[idx - 1] == b'.';
        let before_colons = idx >= 2 && b[idx - 1] == b':' && b[idx - 2] == b':';
        if after_ok && (before_dot || before_colons) {
            let tail = code[end..].trim_start();
            if tail.starts_with('(') || tail.starts_with("::<") {
                return true;
            }
        }
        start = end;
    }
    false
}

/// Extracts top-level and inline-`mod` `pub const` / `pub static` declarations
/// `(qual_name, line, initializer)` from a stripped Rust source file.
fn extract_pub_consts_in_mod(cleaned: &str, base_mod: &str) -> Vec<(String, usize, String)> {
    let mut out = Vec::new();
    let mut brace_depth = 0usize;
    let mut mod_stack: Vec<(usize, String)> = Vec::new();
    let mut pending_mod: Option<String> = None;
    let mut current: Option<(String, usize, String)> = None;

    for (idx, line) in cleaned.lines().enumerate() {
        let trimmed = strip_leading_outer_attrs(line);
        let mod_depth = mod_stack.last().map_or(0, |(d, _)| *d);
        if current.is_none() && brace_depth == mod_depth {
            if pending_mod.is_none()
                && let Some(mname) = parse_inline_mod_name(trimmed)
            {
                pending_mod = Some(mname);
            }
            let after_kw = if let Some(rest) = trimmed.strip_prefix("pub const ") {
                if rest.starts_with("fn ") || rest.starts_with("unsafe fn ") {
                    None
                } else {
                    Some(rest)
                }
            } else if let Some(rest) = trimmed.strip_prefix("pub static mut ") {
                Some(rest)
            } else {
                trimmed.strip_prefix("pub static ")
            };
            if let Some(rest) = after_kw {
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if !name.is_empty() && name != "fn" {
                    let qual = join_mod_path(&current_mod_path(base_mod, &mod_stack), &name);
                    let init = rest
                        .find('=')
                        .map(|eq| rest[eq + 1..].to_string())
                        .unwrap_or_default();
                    let has_stmt_semi = {
                        let mut bdepth = 0usize;
                        let mut found = false;
                        for ch in line.chars() {
                            match ch {
                                '[' => bdepth += 1,
                                ']' => bdepth = bdepth.saturating_sub(1),
                                ';' if bdepth == 0 => {
                                    found = true;
                                    break;
                                }
                                _ => {}
                            }
                        }
                        found
                    };
                    if has_stmt_semi {
                        out.push((qual, idx + 1, init));
                    } else {
                        current = Some((qual, idx + 1, init));
                    }
                }
            }
        } else if let Some((_, _, ref mut acc)) = current {
            acc.push('\n');
            acc.push_str(line);
        }

        for ch in line.chars() {
            match ch {
                '{' => {
                    brace_depth += 1;
                    if current.is_none()
                        && let Some(mname) = pending_mod.take()
                    {
                        mod_stack.push((brace_depth, mname));
                    }
                }
                '}' => {
                    if mod_stack.last().is_some_and(|(d, _)| *d == brace_depth) {
                        mod_stack.pop();
                    }
                    brace_depth = brace_depth.saturating_sub(1);
                }
                ';' => {
                    if pending_mod.is_some() {
                        pending_mod = None;
                    }
                    let cur_mod_depth = mod_stack.last().map_or(0, |(d, _)| *d);
                    if brace_depth == cur_mod_depth
                        && let Some(done) = current.take()
                    {
                        out.push(done);
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(done) = current.take() {
        out.push(done);
    }
    out
}

fn split_mod_and_leaf(qual: &str) -> (&str, &str) {
    match qual.rsplit_once("::") {
        Some((m, leaf)) => (m, leaf),
        None => ("", qual),
    }
}

/// Checks if `start` or any target reachable via explicit or module-scoped glob `pub use`
/// re-exports exists in `target_map` or `visited`.
fn expand_reexport_targets(
    node: &(String, String),
    reexport_edges: &HashMap<(String, String), Vec<(String, String)>>,
    glob_reexports: &HashMap<(String, String), Vec<(String, String)>>,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(targets) = reexport_edges.get(node) {
        out.extend(targets.iter().cloned());
    }
    let (mod_pfx, leaf) = split_mod_and_leaf(&node.1);
    if let Some(gtargets) = glob_reexports.get(&(node.0.clone(), mod_pfx.to_string())) {
        for (gcrate, gmod) in gtargets {
            out.push((gcrate.clone(), join_mod_path(gmod, leaf)));
        }
    }
    out
}

/// Checks if `node` OR any target reachable from `node` strictly via `pub use` re-exports
/// is present in `visited` (the Layer-1 `l2-server` transitive closure).
fn is_reachable_via_reexport(
    start: &(String, String),
    visited: &HashSet<(String, String)>,
    reexport_edges: &HashMap<(String, String), Vec<(String, String)>>,
    glob_reexports: &HashMap<(String, String), Vec<(String, String)>>,
) -> bool {
    let mut stack = vec![start.clone()];
    let mut seen = HashSet::new();
    seen.insert(start.clone());
    while let Some(cur) = stack.pop() {
        if visited.contains(&cur) {
            return true;
        }
        for target in expand_reexport_targets(&cur, reexport_edges, glob_reexports) {
            if seen.insert(target.clone()) {
                stack.push(target);
            }
        }
    }
    false
}

/// Resolves `(crate_ident, sym)` through explicit and glob `pub use` re-exports
/// to its declaring `(crate_ident, qual_sym, file, line)` if found.
fn resolve_symbol_location(
    start: &(String, String),
    symbol_locs: &HashMap<(String, String), (String, usize)>,
    reexport_edges: &HashMap<(String, String), Vec<(String, String)>>,
    glob_reexports: &HashMap<(String, String), Vec<(String, String)>>,
) -> Option<(String, String, String, usize)> {
    let mut stack = vec![start.clone()];
    let mut seen = HashSet::new();
    seen.insert(start.clone());
    while let Some(cur) = stack.pop() {
        if let Some((file, line)) = symbol_locs.get(&cur) {
            return Some((cur.0, cur.1, file.clone(), *line));
        }
        for target in expand_reexport_targets(&cur, reexport_edges, glob_reexports) {
            if seen.insert(target.clone()) {
                stack.push(target);
            }
        }
    }
    None
}

/// Resolves a referenced type `(crate_ident, type_path)` through explicit and glob `pub use`
/// re-exports to all matching `(decl_crate, decl_type_key)` entries in `crate_type_methods`.
fn resolve_type_targets(
    start: &(String, String),
    crate_type_methods: &HashMap<String, HashMap<String, HashSet<String>>>,
    reexport_edges: &HashMap<(String, String), Vec<(String, String)>>,
    glob_reexports: &HashMap<(String, String), Vec<(String, String)>>,
) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut stack = vec![start.clone()];
    let mut seen = HashSet::new();
    seen.insert(start.clone());
    while let Some(cur) = stack.pop() {
        if crate_type_methods
            .get(&cur.0)
            .is_some_and(|tm| tm.contains_key(&cur.1))
        {
            found.push(cur.clone());
        }
        for target in expand_reexport_targets(&cur, reexport_edges, glob_reexports) {
            if seen.insert(target.clone()) {
                stack.push(target);
            }
        }
    }
    found
}

/// Returns true if `(crate_ident, sym)` resolves (directly or via re-export) to a free function.
fn resolves_to_free_fn(
    start: &(String, String),
    crate_defined_free_fns: &HashMap<String, HashSet<String>>,
    crate_defined_consts: &HashMap<String, HashSet<String>>,
    reexport_edges: &HashMap<(String, String), Vec<(String, String)>>,
    glob_reexports: &HashMap<(String, String), Vec<(String, String)>>,
) -> (bool, bool) {
    let mut is_free = false;
    let mut is_const = false;
    let mut stack = vec![start.clone()];
    let mut seen = HashSet::new();
    seen.insert(start.clone());
    while let Some(cur) = stack.pop() {
        if crate_defined_consts
            .get(&cur.0)
            .is_some_and(|s| s.contains(&cur.1))
        {
            is_const = true;
        }
        if crate_defined_free_fns
            .get(&cur.0)
            .is_some_and(|s| s.contains(&cur.1))
        {
            is_free = true;
        }
        for target in expand_reexport_targets(&cur, reexport_edges, glob_reexports) {
            if seen.insert(target.clone()) {
                stack.push(target);
            }
        }
    }
    (is_free, is_const)
}

/// Scans `body` for direct intra-crate module-qualified calls (`sub::fn_name(` or `crate::sub::fn_name(`)
/// and `self::fn_name(` / `super::fn_name(`, resolving them relative to `caller_mod`.
fn collect_intra_crate_qualified_calls(
    body: &str,
    caller_mod: &str,
    local_free_fns: &HashSet<String>,
    out: &mut Vec<String>,
) {
    let bytes = body.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        if is_ident_byte(bytes[i]) {
            let start = i;
            if start > 0 && bytes[start - 1] == b'.' {
                while i < len && is_ident_byte(bytes[i]) {
                    i += 1;
                }
                continue;
            }
            let mut segs: Vec<&str> = Vec::new();
            let mut cur = start;
            loop {
                let s0 = cur;
                while cur < len && is_ident_byte(bytes[cur]) {
                    cur += 1;
                }
                if cur == s0 {
                    break;
                }
                segs.push(&body[s0..cur]);
                if body[cur..].starts_with("::") && !body[cur..].starts_with("::<") {
                    cur += 2;
                } else {
                    break;
                }
            }
            if segs.len() >= 2 && is_call_site_tail(&body[cur..]) {
                let joined = segs.join("::");
                let resolved = resolve_relative_mod(caller_mod, &joined);
                if local_free_fns.contains(&resolved) {
                    out.push(resolved);
                } else if local_free_fns.contains(&joined) {
                    out.push(joined);
                }
            }
            i = cur.max(start + 1);
        } else {
            i += 1;
        }
    }
}

/// Extracts local `use crate::...;`, `use self::...;`, and `use super::...;` items inside a core file.
fn extract_intra_crate_use_items(cleaned: &str, file_mod: &str) -> (Vec<UseItem>, Vec<String>) {
    let mut items = Vec::new();
    let mut globs = Vec::new();
    let bytes = cleaned.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        let at_word_start = i == 0 || !is_ident_byte(bytes[i - 1]);
        if at_word_start && cleaned[i..].starts_with("use") {
            let after_use = i + 3;
            if after_use < len && bytes[after_use].is_ascii_whitespace() {
                let end = scan_use_stmt_end(bytes, after_use);
                let stmt_raw = &cleaned[after_use..end];
                let stmt: String = stmt_raw.split_whitespace().collect::<Vec<_>>().join(" ");
                let stmt = stmt.replace(" :: ", "::").replace(":: ", "::").replace(" ::", "::");
                let prefix_opt = if let Some(rest) = stmt.strip_prefix("crate::") {
                    Some(("", rest))
                } else if let Some(rest) = stmt.strip_prefix("self::") {
                    Some((file_mod, rest))
                } else if stmt.starts_with("super::") {
                    Some(("__SUPER__", stmt.as_str()))
                } else {
                    None
                };
                if let Some((base, rest)) = prefix_opt {
                    let mut raw_items = Vec::new();
                    let mut raw_globs = Vec::new();
                    parse_use_tree_items(
                        if base == "__SUPER__" { "" } else { base },
                        rest,
                        &mut raw_items,
                        &mut raw_globs,
                    );
                    for mut it in raw_items {
                        if base == "__SUPER__" {
                            it.orig_path = resolve_relative_mod(file_mod, &it.orig_path);
                        }
                        items.push(it);
                    }
                    for g in raw_globs {
                        globs.push(if base == "__SUPER__" {
                            resolve_relative_mod(file_mod, &g)
                        } else {
                            g
                        });
                    }
                }
                i = (end + 1).min(len);
                continue;
            }
        }
        let ch = cleaned[i..].chars().next().unwrap_or(' ');
        i += ch.len_utf8();
    }
    (items, globs)
}

fn empty_unwired_err(err: String) -> UnwiredRulesScanResult {
    UnwiredRulesScanResult {
        ok: false,
        total_pub_fns: 0,
        wired_count: 0,
        oracle_refs_checked: 0,
        oracle_refs_wired: 0,
        unwired: Vec::new(),
        verification_note: STATIC_WIRING_NOTE.to_string(),
        error: Some(err),
    }
}

/// Scans `crates/l2-c4-rules-core/src/` for all `pub fn` items AND scans all non-test
/// oracle modules under `crates/l2-base-c4-verifier/src/oracles/` for every referenced
/// Layer-1 core `pub fn`, `pub const`/`pub static`, or `Type::method`, verifying each is
/// transitively reachable via actual call sites from Layer-1 non-test, non-bot
/// `crates/l2-server/src/` code (excluding `game_server/bots/`, `#[cfg(feature = "bots")]`,
/// `#[cfg_attr(not(feature = "bots"), allow(dead_code))]`, bot crates, `l2-c4-conformance`,
/// and `l2-base-c4-verifier`).
pub fn scan_unwired_rules_core(repo_root: &Path) -> UnwiredRulesScanResult {
    let rules_crate = "l2_c4_rules_core";
    let rules_dir = repo_root.join("crates").join("l2-c4-rules-core").join("src");
    let server_dir = repo_root.join("crates").join("l2-server").join("src");
    let oracles_dir = repo_root
        .join("crates")
        .join("l2-base-c4-verifier")
        .join("src")
        .join("oracles");
    let mut rule_files = Vec::new();
    let mut server_files = Vec::new();

    if let Err(err) = collect_rs_files(&rules_dir, true, &mut rule_files)
        .and_then(|()| collect_rs_files(&server_dir, true, &mut server_files))
    {
        return empty_unwired_err(err);
    }

    let core_crates = match discover_layer1_core_crates(repo_root) {
        Ok(c) => c,
        Err(err) => return empty_unwired_err(err),
    };
    let known_crates: HashSet<String> = core_crates.iter().map(|(c, _)| c.clone()).collect();

    // 1. Collect declared `pub fn` items in `l2-c4-rules-core/src/` with submodule-qualified keys.
    let mut rules_corpus = String::new();
    let mut declared: Vec<(String, String, usize)> = Vec::new();
    for path in &rule_files {
        let raw = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => return empty_unwired_err(format!("Failed reading {}: {e}", path.display())),
        };
        let cleaned = strip_rust_comments_strings_and_tests(&raw);
        let mod_path = file_mod_path(&rules_dir, path);
        let rel = path
            .strip_prefix(repo_root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        for (qual_name, line) in extract_pub_fns_in_mod(&cleaned, &mod_path) {
            declared.push((qual_name, rel.clone(), line));
        }
        rules_corpus.push_str(&cleaned);
        rules_corpus.push('\n');
    }

    // 2. Index every Layer-1 core crate with submodule-qualified keys (no intra-crate collisions!).
    struct CoreFileData {
        mod_path: String,
        cleaned: String,
        fns: Vec<CoreFnDef>,
        consts: Vec<(String, usize, String)>,
    }
    let mut crate_files_data: HashMap<String, Vec<CoreFileData>> = HashMap::new();
    let mut crate_defined_free_fns: HashMap<String, HashSet<String>> = HashMap::new();
    let mut crate_free_fn_leaves: HashMap<String, HashMap<String, Vec<String>>> = HashMap::new();
    let mut crate_defined_consts: HashMap<String, HashSet<String>> = HashMap::new();
    let mut crate_type_methods: HashMap<String, HashMap<String, HashSet<String>>> = HashMap::new();
    let mut symbol_locs: HashMap<(String, String), (String, usize)> = HashMap::new();
    let mut crate_corpus: HashMap<String, String> = HashMap::new();
    let mut reexport_edges: HashMap<(String, String), Vec<(String, String)>> = HashMap::new();
    let mut glob_reexports: HashMap<(String, String), Vec<(String, String)>> = HashMap::new();

    for (crate_ident, src_dir) in &core_crates {
        let mut files = Vec::new();
        if let Err(err) = collect_rs_files(src_dir, true, &mut files) {
            return empty_unwired_err(err);
        }
        let mut fdatas = Vec::with_capacity(files.len());
        let free_set = crate_defined_free_fns.entry(crate_ident.clone()).or_default();
        let leaf_map = crate_free_fn_leaves.entry(crate_ident.clone()).or_default();
        let const_set = crate_defined_consts.entry(crate_ident.clone()).or_default();
        let tm_map = crate_type_methods.entry(crate_ident.clone()).or_default();
        let corpus = crate_corpus.entry(crate_ident.clone()).or_default();
        for path in &files {
            let raw = match fs::read_to_string(path) {
                Ok(s) => s,
                Err(e) => return empty_unwired_err(format!("Failed reading {}: {e}", path.display())),
            };
            let cleaned = strip_rust_comments_strings_and_tests(&raw);
            let mod_path = file_mod_path(src_dir, path);
            let rel = path
                .strip_prefix(repo_root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            for (qual_name, line) in extract_pub_fns_in_mod(&cleaned, &mod_path) {
                symbol_locs
                    .entry((crate_ident.clone(), qual_name))
                    .or_insert_with(|| (rel.clone(), line));
            }
            let consts = extract_pub_consts_in_mod(&cleaned, &mod_path);
            for (qual_name, line, _) in &consts {
                const_set.insert(qual_name.clone());
                symbol_locs
                    .entry((crate_ident.clone(), qual_name.clone()))
                    .or_insert_with(|| (rel.clone(), *line));
            }
            let fns = extract_fn_defs_with_bodies_in_mod(&cleaned, &mod_path);
            for fdef in &fns {
                if let Some(ty) = &fdef.impl_ty {
                    tm_map.entry(ty.clone()).or_default().insert(fdef.name.clone());
                    symbol_locs
                        .entry((crate_ident.clone(), fn_node_key(&fdef.name, Some(ty))))
                        .or_insert_with(|| (rel.clone(), 1));
                } else {
                    free_set.insert(fdef.name.clone());
                    let (_, leaf) = split_mod_and_leaf(&fdef.name);
                    leaf_map
                        .entry(leaf.to_string())
                        .or_default()
                        .push(fdef.name.clone());
                }
            }
            let (explicit_rx, glob_rx) =
                extract_pub_use_reexports(&cleaned, crate_ident, &mod_path, &known_crates);
            for (exported_key, dep, orig) in explicit_rx {
                if dep == *crate_ident && orig == exported_key {
                    continue;
                }
                reexport_edges
                    .entry((crate_ident.clone(), exported_key))
                    .or_default()
                    .push((dep, orig));
            }
            for (exported_mod, dep, orig_mod) in glob_rx {
                let list = glob_reexports
                    .entry((crate_ident.clone(), exported_mod))
                    .or_default();
                let target = (dep, orig_mod);
                if !list.contains(&target) {
                    list.push(target);
                }
            }
            corpus.push_str(&cleaned);
            corpus.push('\n');
            fdatas.push(CoreFileData {
                mod_path,
                cleaned,
                fns,
                consts,
            });
        }
        crate_files_data.insert(crate_ident.clone(), fdatas);
    }

    // 3. Build call graph edges `(caller_crate, caller_key) -> (callee_crate, callee_key)`.
    let mut call_edges: HashMap<(String, String), Vec<(String, String)>> = HashMap::new();
    for (crate_ident, fdatas) in &crate_files_data {
        let local_free_fns = crate_defined_free_fns.get(crate_ident);
        let local_leaf_map = crate_free_fn_leaves.get(crate_ident);
        let local_consts = crate_defined_consts.get(crate_ident);
        let local_type_methods = crate_type_methods.get(crate_ident);
        for fd in fdatas {
            let (intra_uses, intra_globs) = extract_intra_crate_use_items(&fd.cleaned, &fd.mod_path);
            let mut dep_refs_cache: Vec<(String, String)> = Vec::new();
            for dep in &known_crates {
                if dep == crate_ident {
                    continue;
                }
                let dep_pfx = format!("{dep}::");
                if !fd.cleaned.contains(&dep_pfx) {
                    continue;
                }
                let refs = extract_crate_refs(&fd.cleaned, dep);
                if !refs.ident_refs.is_empty()
                    || !refs.called_fns.is_empty()
                    || !refs.type_refs.is_empty()
                    || !refs.glob_prefixes.is_empty()
                {
                    let dep_use_stmts = extract_dep_use_stmts(&fd.cleaned, dep);
                    dep_refs_cache.push((dep.clone(), dep_use_stmts));
                }
            }

            // Edges from `pub const` / `pub static` initializers to local fns/consts.
            for (cname, _, init_body) in &fd.consts {
                if init_body.is_empty() {
                    continue;
                }
                let (cmod, _) = split_mod_and_leaf(cname);
                let caller = (crate_ident.clone(), cname.clone());
                let edges = call_edges.entry(caller).or_default();
                if let Some(defs) = local_free_fns {
                    let mut qual_calls = Vec::new();
                    collect_intra_crate_qualified_calls(init_body, cmod, defs, &mut qual_calls);
                    for q in qual_calls {
                        edges.push((crate_ident.clone(), q));
                    }
                    if let Some(lmap) = local_leaf_map {
                        for (leaf, targets) in lmap {
                            if !has_free_call(init_body, leaf) {
                                continue;
                            }
                            let same_mod = join_mod_path(cmod, leaf);
                            if targets.contains(&same_mod) {
                                edges.push((crate_ident.clone(), same_mod));
                            } else if targets.len() == 1 {
                                edges.push((crate_ident.clone(), targets[0].clone()));
                            }
                        }
                    }
                }
                if let Some(cdefs) = local_consts {
                    for callee_const in cdefs {
                        let (_, leaf) = split_mod_and_leaf(callee_const);
                        if callee_const != cname && count_ident_occurrences(init_body, leaf) > 0 {
                            edges.push((crate_ident.clone(), callee_const.clone()));
                        }
                    }
                }
            }

            for fdef in &fd.fns {
                let fn_name = &fdef.name;
                let body = fdef.body.as_str();
                let sig = fdef.sig.as_str();
                let caller_impl_ty = &fdef.impl_ty;
                if body.is_empty() {
                    continue;
                }
                let caller_mod = caller_impl_ty
                    .as_deref()
                    .map(|ty| split_mod_and_leaf(ty).0)
                    .unwrap_or_else(|| split_mod_and_leaf(fn_name).0);
                let caller = (
                    crate_ident.clone(),
                    fn_node_key(fn_name, caller_impl_ty.as_deref()),
                );
                let edges = call_edges.entry(caller).or_default();

                // Intra-crate calls: strictly respect submodule boundaries (no leaf collisions!).
                if let Some(defs) = local_free_fns {
                    let mut qual_calls = Vec::new();
                    collect_intra_crate_qualified_calls(body, caller_mod, defs, &mut qual_calls);
                    for q in qual_calls {
                        if q != *fn_name || caller_impl_ty.is_some() {
                            edges.push((crate_ident.clone(), q));
                        }
                    }
                    // Same-module bare calls (never matches another module's colliding leaf!).
                    let same_mod_prefix = if caller_mod.is_empty() {
                        String::new()
                    } else {
                        format!("{caller_mod}::")
                    };
                    for target in defs {
                        let matches_mod = if caller_mod.is_empty() {
                            !target.contains("::")
                        } else {
                            target
                                .strip_prefix(&same_mod_prefix)
                                .is_some_and(|rest| !rest.contains("::"))
                        };
                        if matches_mod
                            && (caller_impl_ty.is_some() || target != fn_name)
                        {
                            let (_, leaf) = split_mod_and_leaf(target);
                            if has_free_call(body, leaf) {
                                edges.push((crate_ident.clone(), target.clone()));
                            }
                        }
                    }
                    // Explicit intra-crate `use` imports in the file.
                    for it in &intra_uses {
                        if has_free_call(body, &it.local) {
                            let target = (crate_ident.clone(), it.orig_path.clone());
                            if defs.contains(&it.orig_path)
                                || reexport_edges.contains_key(&target)
                            {
                                edges.push(target);
                            }
                        }
                    }
                    for gmod in &intra_globs {
                        for target in defs {
                            let (tmod, leaf) = split_mod_and_leaf(target);
                            if tmod == gmod && has_free_call(body, leaf) {
                                edges.push((crate_ident.clone(), target.clone()));
                            }
                        }
                    }
                }
                if let Some(cdefs) = local_consts {
                    for callee_const in cdefs {
                        let (cmod, leaf) = split_mod_and_leaf(callee_const);
                        if (cmod == caller_mod || body.contains(callee_const.as_str()))
                            && count_ident_occurrences(body, leaf) > 0
                        {
                            edges.push((crate_ident.clone(), callee_const.clone()));
                        }
                    }
                    for it in &intra_uses {
                        if cdefs.contains(&it.orig_path)
                            && count_ident_occurrences(body, &it.local) > 0
                        {
                            edges.push((crate_ident.clone(), it.orig_path.clone()));
                        }
                    }
                }
                if let Some(tm_map) = local_type_methods {
                    for (ty, methods) in tm_map {
                        let (_, ty_leaf) = split_mod_and_leaf(ty);
                        let same_impl = caller_impl_ty.as_deref() == Some(ty.as_str());
                        let ty_mentioned = same_impl
                            || count_ident_occurrences(body, ty_leaf) > 0
                            || count_ident_occurrences(sig, ty_leaf) > 0;
                        if !ty_mentioned {
                            continue;
                        }
                        for m in methods {
                            if same_impl && m == fn_name {
                                continue;
                            }
                            if has_method_or_assoc_call(body, m) {
                                edges.push((crate_ident.clone(), fn_node_key(m, Some(ty))));
                            }
                        }
                    }
                }

                // Cross-crate calls: require call-site syntax for free fns; allow ident match for consts/types.
                for (dep, dep_use_stmts) in &dep_refs_cache {
                    let body_refs = if !dep_use_stmts.is_empty() || body.contains(&format!("{dep}::")) {
                        Some(extract_crate_refs(&format!("{dep_use_stmts}\n{body}"), dep))
                    } else {
                        None
                    };
                    if let Some(brefs) = &body_refs {
                        for sym in &brefs.called_fns {
                            edges.push((dep.clone(), sym.clone()));
                        }
                        for sym in &brefs.ident_refs {
                            let (is_free, is_const) = resolves_to_free_fn(
                                &(dep.clone(), sym.clone()),
                                &crate_defined_free_fns,
                                &crate_defined_consts,
                                &reexport_edges,
                                &glob_reexports,
                            );
                            if is_const || !is_free {
                                edges.push((dep.clone(), sym.clone()));
                            }
                        }
                        for gmod in &brefs.glob_prefixes {
                            if let Some(defs) = crate_defined_free_fns.get(dep) {
                                for callee_name in defs {
                                    let (cmod, leaf) = split_mod_and_leaf(callee_name);
                                    if (gmod.is_empty() || cmod == gmod)
                                        && has_free_call(body, leaf)
                                    {
                                        edges.push((dep.clone(), callee_name.clone()));
                                    }
                                }
                            }
                            if let Some(cdefs) = crate_defined_consts.get(dep) {
                                for callee_const in cdefs {
                                    let (cmod, leaf) = split_mod_and_leaf(callee_const);
                                    if (gmod.is_empty() || cmod == gmod)
                                        && count_ident_occurrences(body, leaf) > 0
                                    {
                                        edges.push((dep.clone(), callee_const.clone()));
                                    }
                                }
                            }
                        }
                        // Method / associated calls on types imported or qualified from `dep`.
                        for tsym in &brefs.type_refs {
                            let targets = resolve_type_targets(
                                &(dep.clone(), tsym.clone()),
                                &crate_type_methods,
                                &reexport_edges,
                                &glob_reexports,
                            );
                            for (tcrate, tkey) in targets {
                                if let Some(methods) =
                                    crate_type_methods.get(&tcrate).and_then(|tm| tm.get(&tkey))
                                {
                                    for m in methods {
                                        let assoc_hit = brefs
                                            .assoc_calls
                                            .contains(&format!("{tsym}::{m}"));
                                        if assoc_hit || has_method_or_assoc_call(body, m) {
                                            edges.push((tcrate.clone(), fn_node_key(m, Some(&tkey))));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 4. Seed BFS strictly from Layer-1 non-test, non-bot `crates/l2-server/src/`.
    let mut queue: std::collections::VecDeque<(String, String)> = std::collections::VecDeque::new();
    let mut visited: HashSet<(String, String)> = HashSet::new();
    let push_node = |node: (String, String),
                         q: &mut std::collections::VecDeque<(String, String)>,
                         v: &mut HashSet<(String, String)>| {
        if v.insert(node.clone()) {
            q.push_back(node);
        }
    };

    for path in &server_files {
        let raw = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => return empty_unwired_err(format!("Failed reading {}: {e}", path.display())),
        };
        let cleaned = strip_rust_comments_strings_tests_and_bots(&raw);
        for (crate_ident, _) in &core_crates {
            let pfx = format!("{crate_ident}::");
            if !cleaned.contains(&pfx) {
                continue;
            }
            let refs = extract_crate_refs(&cleaned, crate_ident);
            // Free functions require an actual call site (`(` or `::<`).
            for sym in &refs.called_fns {
                push_node((crate_ident.clone(), sym.clone()), &mut queue, &mut visited);
            }
            // Bare identifier references only seed constants/statics/types (never free fns like `let _ = fn_name;`).
            for sym in &refs.ident_refs {
                let node = (crate_ident.clone(), sym.clone());
                let (is_free, is_const) = resolves_to_free_fn(
                    &node,
                    &crate_defined_free_fns,
                    &crate_defined_consts,
                    &reexport_edges,
                    &glob_reexports,
                );
                if is_const || !is_free {
                    push_node(node, &mut queue, &mut visited);
                }
            }
            for gmod in &refs.glob_prefixes {
                if let Some(defs) = crate_defined_free_fns.get(crate_ident) {
                    for d in defs {
                        let (dmod, leaf) = split_mod_and_leaf(d);
                        if (gmod.is_empty() || dmod == gmod)
                            && has_free_call(&refs.non_use_code, leaf)
                        {
                            push_node((crate_ident.clone(), d.clone()), &mut queue, &mut visited);
                        }
                    }
                }
                if let Some(cdefs) = crate_defined_consts.get(crate_ident) {
                    for c in cdefs {
                        let (cmod, leaf) = split_mod_and_leaf(c);
                        if (gmod.is_empty() || cmod == gmod)
                            && count_ident_occurrences(&refs.non_use_code, leaf) > 0
                        {
                            push_node((crate_ident.clone(), c.clone()), &mut queue, &mut visited);
                        }
                    }
                }
                if let Some(gtargets) = glob_reexports.get(&(crate_ident.clone(), gmod.clone())) {
                    for (gcrate, gtarget_mod) in gtargets {
                        if let Some(defs) = crate_defined_free_fns.get(gcrate) {
                            for d in defs {
                                let (dmod, leaf) = split_mod_and_leaf(d);
                                if dmod == gtarget_mod
                                    && has_free_call(&refs.non_use_code, leaf)
                                {
                                    push_node((gcrate.clone(), d.clone()), &mut queue, &mut visited);
                                }
                            }
                        }
                        if let Some(cdefs) = crate_defined_consts.get(gcrate) {
                            for c in cdefs {
                                let (cmod, leaf) = split_mod_and_leaf(c);
                                if cmod == gtarget_mod
                                    && count_ident_occurrences(&refs.non_use_code, leaf) > 0
                                {
                                    push_node((gcrate.clone(), c.clone()), &mut queue, &mut visited);
                                }
                            }
                        }
                    }
                }
            }
            // Method / associated calls on types imported or path-qualified from `crate_ident`.
            for tsym in &refs.type_refs {
                let targets = resolve_type_targets(
                    &(crate_ident.clone(), tsym.clone()),
                    &crate_type_methods,
                    &reexport_edges,
                    &glob_reexports,
                );
                for (tcrate, tkey) in targets {
                    if let Some(methods) =
                        crate_type_methods.get(&tcrate).and_then(|tm| tm.get(&tkey))
                    {
                        for m in methods {
                            let assoc_hit = refs.assoc_calls.contains(&format!("{tsym}::{m}"));
                            if assoc_hit || has_method_or_assoc_call(&refs.non_use_code, m) {
                                push_node(
                                    (tcrate.clone(), fn_node_key(m, Some(&tkey))),
                                    &mut queue,
                                    &mut visited,
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    // 5. BFS closure over explicit + module-scoped glob re-exports and call edges.
    while let Some(node) = queue.pop_front() {
        for target in expand_reexport_targets(&node, &reexport_edges, &glob_reexports) {
            let defined = crate_defined_free_fns
                .get(&target.0)
                .is_some_and(|s| s.contains(&target.1))
                || crate_defined_consts
                    .get(&target.0)
                    .is_some_and(|s| s.contains(&target.1))
                || crate_type_methods
                    .get(&target.0)
                    .is_some_and(|tm| tm.contains_key(&target.1))
                || reexport_edges.contains_key(&target)
                || glob_reexports.contains_key(&(
                    target.0.clone(),
                    split_mod_and_leaf(&target.1).0.to_string(),
                ));
            if defined {
                push_node(target, &mut queue, &mut visited);
            }
        }
        if let Some(callees) = call_edges.get(&node) {
            for callee in callees {
                push_node(callee.clone(), &mut queue, &mut visited);
            }
        }
    }

    // 6. Audit all declared `pub fn` items in `l2-c4-rules-core`.
    let total_pub_fns = declared.len();
    let mut wired_count = 0usize;
    let mut unwired = Vec::new();
    let mut unwired_keys: HashMap<(String, String), usize> = HashMap::new();
    for (name, file, line) in declared {
        let key = (rules_crate.to_string(), name.clone());
        let is_wired = visited.contains(&key);
        if is_wired {
            wired_count += 1;
        } else {
            let (_, leaf) = split_mod_and_leaf(&name);
            let called_internally = count_ident_occurrences(&rules_corpus, leaf) > 1;
            let idx = unwired.len();
            unwired.push(UnwiredRuleFn {
                crate_name: rules_crate.replace('_', "-"),
                name,
                file,
                line,
                called_internally,
                referenced_by: Vec::new(),
            });
            unwired_keys.insert(key, idx);
        }
    }

    // 7. Audit ALL domain functions, consts/statics, and `Type::method` calls referenced
    // from non-test oracle files in `crates/l2-base-c4-verifier/src/oracles/`.
    let mut oracle_ref_sources: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    if oracles_dir.is_dir() {
        let mut oracle_files = Vec::new();
        if let Err(err) = collect_rs_files(&oracles_dir, true, &mut oracle_files) {
            return empty_unwired_err(err);
        }
        for path in &oracle_files {
            let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if fname == "mod.rs" {
                continue;
            }
            let raw = match fs::read_to_string(path) {
                Ok(s) => s,
                Err(e) => return empty_unwired_err(format!("Failed reading {}: {e}", path.display())),
            };
            let cleaned = strip_rust_comments_strings_and_tests(&raw);
            for (crate_ident, _) in &core_crates {
                if crate_ident == "l2_c4_protocol" {
                    continue;
                }
                let pfx = format!("{crate_ident}::");
                if !cleaned.contains(&pfx) {
                    continue;
                }
                let refs = extract_crate_refs(&cleaned, crate_ident);
                for sym in refs.called_fns.iter().chain(refs.ident_refs.iter()) {
                    let node = (crate_ident.clone(), sym.clone());
                    let is_free_or_const = resolve_symbol_location(
                        &node,
                        &symbol_locs,
                        &reexport_edges,
                        &glob_reexports,
                    )
                    .is_some();
                    if is_free_or_const {
                        let (is_free, is_const) = resolves_to_free_fn(
                            &node,
                            &crate_defined_free_fns,
                            &crate_defined_consts,
                            &reexport_edges,
                            &glob_reexports,
                        );
                        if !is_free || is_const || refs.called_fns.contains(sym) {
                            oracle_ref_sources
                                .entry(node)
                                .or_default()
                                .insert(fname.to_string());
                        }
                    }
                }
                for tsym in &refs.type_refs {
                    let targets = resolve_type_targets(
                        &(crate_ident.clone(), tsym.clone()),
                        &crate_type_methods,
                        &reexport_edges,
                        &glob_reexports,
                    );
                    for (tcrate, tkey) in targets {
                        if let Some(methods) =
                            crate_type_methods.get(&tcrate).and_then(|tm| tm.get(&tkey))
                        {
                            for m in methods {
                                let assoc_hit = refs.assoc_calls.contains(&format!("{tsym}::{m}"));
                                if assoc_hit || has_method_or_assoc_call(&refs.non_use_code, m) {
                                    let mnode = (tcrate.clone(), fn_node_key(m, Some(&tkey)));
                                    oracle_ref_sources
                                        .entry(mnode)
                                        .or_default()
                                        .insert(fname.to_string());
                                }
                            }
                        }
                    }
                }
                for gmod in &refs.glob_prefixes {
                    if let Some(defs) = crate_defined_free_fns.get(crate_ident) {
                        for d in defs {
                            let (dmod, leaf) = split_mod_and_leaf(d);
                            if (gmod.is_empty() || dmod == gmod)
                                && has_free_call(&refs.non_use_code, leaf)
                            {
                                oracle_ref_sources
                                    .entry((crate_ident.clone(), d.clone()))
                                    .or_default()
                                    .insert(fname.to_string());
                            }
                        }
                    }
                    if let Some(cdefs) = crate_defined_consts.get(crate_ident) {
                        for c in cdefs {
                            let (cmod, leaf) = split_mod_and_leaf(c);
                            if (gmod.is_empty() || cmod == gmod)
                                && count_ident_occurrences(&refs.non_use_code, leaf) > 0
                            {
                                oracle_ref_sources
                                    .entry((crate_ident.clone(), c.clone()))
                                    .or_default()
                                    .insert(fname.to_string());
                            }
                        }
                    }
                }
            }
        }
    }

    let mut oracle_refs_checked = 0usize;
    let mut oracle_refs_wired = 0usize;
    for (node, sources) in oracle_ref_sources {
        let Some((decl_crate, decl_sym, decl_file, decl_line)) =
            resolve_symbol_location(&node, &symbol_locs, &reexport_edges, &glob_reexports)
        else {
            continue;
        };
        oracle_refs_checked += 1;
        let is_wired = is_reachable_via_reexport(
            &node,
            &visited,
            &reexport_edges,
            &glob_reexports,
        ) || visited.contains(&(decl_crate.clone(), decl_sym.clone()));
        if is_wired {
            oracle_refs_wired += 1;
            continue;
        }
        let canon_key = (decl_crate.clone(), decl_sym.clone());
        let src_list: Vec<String> = sources.into_iter().collect();
        if let Some(&idx) = unwired_keys.get(&canon_key) {
            unwired[idx].referenced_by = src_list;
        } else {
            let (_, leaf) = split_mod_and_leaf(&decl_sym);
            let called_internally = crate_corpus
                .get(&decl_crate)
                .is_some_and(|c| count_ident_occurrences(c, leaf) > 1);
            let idx = unwired.len();
            unwired.push(UnwiredRuleFn {
                crate_name: decl_crate.replace('_', "-"),
                name: decl_sym,
                file: decl_file,
                line: decl_line,
                called_internally,
                referenced_by: src_list,
            });
            unwired_keys.insert(canon_key, idx);
        }
    }

    unwired.sort_by(|a, b| {
        a.crate_name
            .cmp(&b.crate_name)
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.name.cmp(&b.name))
    });
    UnwiredRulesScanResult {
        ok: unwired.is_empty(),
        total_pub_fns,
        wired_count,
        oracle_refs_checked,
        oracle_refs_wired,
        unwired,
        verification_note: STATIC_WIRING_NOTE.to_string(),
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_crate_refs_distinguishes_used_and_unused_imports() {
        let src = r#"
            use l2_clan_core::lifecycle::{used_fn, unused_fn};
            use l2_clan_core::MyEnum as E;
            use l2_siege_core::seven_signs::{self as ssq_core};
            use l2_siege_core::tax::*;
            pub fn run() {
                let _ = used_fn();
                let _ = glob_called();
                let _ = E::Variant;
                let _ = ssq_core::aliased_fn();
                let _ = l2_clan_core::clan_hall::qualified_fn();
                let _ = l2_clan_core::dead_ref;
                let _ = (l2_clan_core::tuple_dead_a, l2_clan_core::tuple_dead_b);
            }
        "#;
        let cleaned = strip_rust_comments_strings_and_tests(src);
        let clan = extract_crate_refs(&cleaned, "l2_clan_core");
        assert!(clan.called_fns.contains("lifecycle::used_fn"));
        assert!(clan.called_fns.contains("clan_hall::qualified_fn"));
        assert!(!clan.ident_refs.contains("lifecycle::unused_fn"));
        assert!(!clan.called_fns.contains("dead_ref"));
        assert!(!clan.called_fns.contains("tuple_dead_a"));
        assert!(!clan.called_fns.contains("tuple_dead_b"));
        assert!(!clan.ident_refs.contains("Variant"));

        let siege = extract_crate_refs(&cleaned, "l2_siege_core");
        assert!(siege.glob_prefixes.contains(&"tax".to_string()));
        assert!(siege.called_fns.contains("seven_signs::aliased_fn"));
        assert!(!siege.ident_refs.contains("self"));
        assert!(has_free_call(&siege.non_use_code, "glob_called"));
        assert_eq!(count_ident_occurrences(&siege.non_use_code, "unused_fn"), 0);
    }

    #[test]
    fn parse_use_tree_handles_unmatched_braces_without_panicking() {
        let mut out = Vec::new();
        let mut globs = Vec::new();
        parse_use_tree_items("", "foo} bar::{alpha, beta}", &mut out, &mut globs);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].orig_path, "bar::alpha");
        assert_eq!(out[1].orig_path, "bar::beta");

        let mut malformed = Vec::new();
        parse_use_tree_items("", "foo} {bar", &mut malformed, &mut globs);
        assert!(malformed.is_empty());

        let src = r#"
            fn helper() { let _ = l2_clan_core::use_hint(); }
            use l2_clan_core::{a}
            pub fn after() { let _ = l2_clan_core::live_fn(); }
        "#;
        let refs = extract_crate_refs(src, "l2_clan_core");
        assert!(refs.called_fns.contains("use_hint"));
        assert!(refs.called_fns.contains("live_fn"));
    }

    #[test]
    fn extract_crate_refs_tracks_qualified_type_assoc_fn() {
        let src = r#"
            pub fn probe() {
                let mut m = l2_hot_combat_core::effects::EffectStatModifiers::default();
                m.apply_stat("x", 1.0);
            }
        "#;
        let refs = extract_crate_refs(src, "l2_hot_combat_core");
        assert!(refs.type_refs.contains("effects::EffectStatModifiers"));
        assert!(
            refs.assoc_calls
                .contains("effects::EffectStatModifiers::default")
        );
    }
}
