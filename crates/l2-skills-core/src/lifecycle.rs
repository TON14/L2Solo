//! Pure-safe Chronicle 4 sonic/force charge lifecycle and cleanse matching helpers.
//!
//! All helpers in this module are shared directly by both `l2-server`
//! (`game_server::skill_requirements`, `game_server::skills`) and
//! `l2-c4-conformance`.

/// C4 sonic/force charge stack expiry duration (10 minutes in milliseconds).
pub const CHARGE_EXPIRY_MS: u64 = 600_000;

/// C4 skill id exempt from the strider-mounted cast restriction (Strider Assault).
pub const MOUNTED_EXEMPT_SKILL_ID: i32 = 325;

/// Resets charge count and expiry deadline on stack expiry or owner death.
#[inline]
pub const fn clear_charges_state() -> (i32, u64) {
    (0, 0)
}

/// Applies a C4 `giveSp` skill grant (`sp.give_sp_skill`): rounds finite
/// `power` with ECMAScript `Math.round` semantics (ties toward `+infinity`)
/// and saturates `current_sp + gained`. Returns `(gained_sp, sp_after)`.
#[inline]
pub fn apply_give_sp(current_sp: i64, power: f64) -> (i64, i64) {
    let gained = if power.is_finite() {
        let rounded = if power == 0.0 || (-0.5..0.0).contains(&power) {
            0.0
        } else {
            let f = power.floor();
            if power - f >= 0.5 {
                f + 1.0
            } else {
                f
            }
        };
        rounded as i64
    } else {
        0
    };
    (gained, current_sp.saturating_add(gained))
}

/// C4 `Attack.shouldConsumeSkillItems`: only `damage`, `effect`, `healPercent`,
/// `siegeFlag`, and `resurrect` casts consume generic reagents at landing.
#[inline]
pub fn should_consume_skill_items(skill_type: &str) -> bool {
    matches!(
        skill_type,
        "damage" | "effect" | "healPercent" | "siegeFlag" | "resurrect" | "unlock"
    )
}

/// Computes `(item_consumed, remaining)` for a generic skill reagent at landing.
#[inline]
pub fn resolve_skill_reagent_outcome(
    skill_type: &str,
    success: bool,
    item_count: i64,
    required: i64,
    should_consume: bool,
) -> (i64, i64) {
    let available = item_count.max(0);
    let needed = required.max(0);
    if success && should_consume && should_consume_skill_items(skill_type) && needed > 0 && available >= needed {
        (needed, available - needed)
    } else {
        (0, available)
    }
}

/// Computes `(allowed, material_consumed, products_created, item_consumed)` for a
/// `createItem` skill cast.
#[inline]
pub fn resolve_create_item_outcome(
    success: bool,
    material_count: i64,
    material_required: i64,
    product_count: i64,
) -> (bool, i64, i64, i64) {
    let available = material_count.max(0);
    let needed = material_required.max(0);
    if success && available >= needed {
        (true, needed, product_count.max(0), 0)
    } else {
        (false, 0, 0, 0)
    }
}

/// Actor state checked by [`evaluate_active_skill_requirements`].
#[derive(Clone, Debug, Default)]
pub struct SkillRequirementState {
    pub skill_id: Option<i32>,
    pub hp: f64,
    pub max_hp: f64,
    pub is_summon: bool,
    pub mounted: bool,
    pub on_wyvern: bool,
    pub summon_valid: bool,
    pub item_count: i64,
    pub material_count: i64,
    pub charges: i32,
    pub weapon_mask: i32,
    pub has_shield: bool,
    pub seated: bool,
    pub clan_leader: bool,
    pub elemental_seeds: bool,
    pub is_night: bool,
    pub siege_attacker: bool,
    pub in_restricted_territory: bool,
    pub actor_sex: i32,
    pub actor_karma: i32,
    pub actor_clan_id: i64,
    pub target_clan_id: i64,
    pub target_level: i32,
    pub has_castle: bool,
    pub has_clan_hall: bool,
    pub firecracker_open_sky: bool,
}

/// Clan residence requirement evaluated by `op_home`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HomeRequirement {
    Homeless,
    Castle,
    ClanHall,
}

/// Companion target category evaluated by `op_companion`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompanionRequirement {
    Any,
    Pet,
    Summon,
}

/// Active-skill requirements checked by [`evaluate_active_skill_requirements`].
#[derive(Clone, Debug, Default)]
pub struct SkillRequirementInput {
    pub hp_cost: Option<f64>,
    pub spell: bool,
    pub summon: bool,
    pub generic_reagent: bool,
    pub item_count: i64,
    pub create_item_material: bool,
    pub material_count: i64,
    pub charges: i32,
    pub weapons_allowed: Option<i32>,
    pub shield: bool,
    pub standing: bool,
    pub hp_percent_at_most: Option<f64>,
    pub clan_leader: bool,
    pub elemental_seeds: bool,
    pub night: bool,
    pub siege_attacker: bool,
    pub not_territory: bool,
    pub require_wyvern: bool,
    pub required_sex: Option<i32>,
    pub alignment_chaotic: Option<bool>,
    pub home: Option<HomeRequirement>,
    pub level_range: Option<(i32, i32)>,
    pub target_my_pledge: bool,
    pub firecracker_clearance: bool,
}

/// Returns `true` when `skill_id` summons a siege golem or siege cannon
/// (`can_summon_siege_golem`: `13` Siege Golem, `299` Wild Hog Cannon).
#[inline]
pub const fn is_siege_golem_summon_skill(skill_id: u32) -> bool {
    matches!(skill_id, 13 | 299)
}

/// Validates a corpse-consumption target (`consume_body`): must be a dead,
/// attackable non-boss NPC (corpse removal prevents double consumption).
#[inline]
pub const fn validate_consume_body_target(
    is_attackable_npc: bool,
    is_dead: bool,
    is_raid_boss: bool,
) -> bool {
    is_attackable_npc && is_dead && !is_raid_boss
}

/// Maps a playable C4 race ID (`0..=4`) to its lowercase race name.
#[inline]
pub const fn player_race_name(race_id: i32) -> &'static str {
    match race_id {
        0 => "human",
        1 => "elf",
        2 => "dark_elf",
        3 => "orc",
        4 => "dwarf",
        _ => "",
    }
}

/// Resolves the required target race string for a skill (`target_race`).
#[inline]
pub fn required_target_race(undead_only: bool, race_override: Option<&str>) -> Option<&str> {
    if let Some(race) = race_override.filter(|r| !r.is_empty()) {
        Some(race)
    } else if undead_only {
        Some("undead")
    } else {
        None
    }
}

/// Returns `true` when a target's race matches `required_race` (accepting
/// optional `"race_"` prefixes and the `target_undead` flag for `"undead"`).
#[inline]
pub fn target_race_matches(required_race: &str, target_race: &str, target_undead: bool) -> bool {
    let want = required_race
        .strip_prefix("race_")
        .unwrap_or(required_race);
    let got = target_race.strip_prefix("race_").unwrap_or(target_race);
    if want.is_empty() {
        return true;
    }
    if want.eq_ignore_ascii_case("undead") && target_undead {
        return true;
    }
    !got.is_empty() && want.eq_ignore_ascii_case(got)
}

/// Returns the alignment requirement for `op_alignment`: `Some(false)` requires
/// lawful (`karma == 0`), `Some(true)` requires chaotic (`karma > 0`).
#[inline]
pub const fn alignment_requirement_for_skill(skill_id: i32) -> Option<bool> {
    match skill_id {
        2213 => Some(false),
        _ => None,
    }
}

/// Checks whether `karma` satisfies `op_alignment`.
#[inline]
pub const fn alignment_satisfied(requires_chaotic: bool, karma: i32) -> bool {
    if requires_chaotic {
        karma > 0
    } else {
        karma == 0
    }
}

/// Returns the clan-residence requirement (`op_home`) for `skill_id`.
#[inline]
pub const fn home_requirement_for_skill(skill_id: i32) -> Option<HomeRequirement> {
    match skill_id {
        2177 => Some(HomeRequirement::ClanHall),
        2178 => Some(HomeRequirement::Castle),
        _ => None,
    }
}

/// Checks whether a player's clan ownership satisfies `op_home`.
#[inline]
pub const fn home_requirement_satisfied(
    req: HomeRequirement,
    has_castle: bool,
    has_clan_hall: bool,
) -> bool {
    match req {
        HomeRequirement::Homeless => !has_castle && !has_clan_hall,
        HomeRequirement::Castle => has_castle,
        HomeRequirement::ClanHall => has_clan_hall,
    }
}

/// Returns the companion target requirement (`op_companion`) for `skill_id`.
#[inline]
pub const fn companion_requirement_for_skill(skill_id: i32) -> Option<CompanionRequirement> {
    match skill_id {
        2179 => Some(CompanionRequirement::Pet),
        _ => None,
    }
}

/// Checks whether a target satisfies `op_companion`.
#[inline]
pub const fn companion_target_matches(
    req: CompanionRequirement,
    is_pet: bool,
    is_summon: bool,
) -> bool {
    match req {
        CompanionRequirement::Any => is_pet || is_summon,
        CompanionRequirement::Pet => is_pet,
        CompanionRequirement::Summon => is_summon && !is_pet,
    }
}

/// Returns `true` when `skill_id` requires being mounted on a wyvern (`op_wyvern`).
#[inline]
pub const fn requires_wyvern_mount(skill_id: i32) -> bool {
    skill_id == 4289
}

/// Returns the vertical open-sky clearance in world units required by `op_use_firecracker`.
#[inline]
pub const fn firecracker_clearance_for_skill(skill_id: i32) -> Option<i32> {
    match skill_id {
        2025 => Some(300),
        _ => None,
    }
}

/// Checks whether geodata confirms open sky above a firecracker user.
/// Returns `true` when geodata is unloaded (`None`) or the ceiling query resolves
/// to the same floor layer as the caster.
#[inline]
pub const fn firecracker_clearance_ok(ground_z: Option<i32>, above_z: Option<i32>) -> bool {
    match (ground_z, above_z) {
        (Some(gz), Some(az)) => gz == az,
        _ => true,
    }
}

/// Returns the inclusive `(min_level, max_level)` target bracket for `check_level`.
#[inline]
pub const fn check_level_range_for_skill(skill_id: i32, level: i32) -> Option<(i32, i32)> {
    match (skill_id, level) {
        (2168, 1) => Some((1, 19)),
        (2168, 2) => Some((20, 39)),
        (2168, 3) => Some((40, 51)),
        (2168, 4) => Some((52, 60)),
        (2168, 5) => Some((61, 75)),
        (2168, 6) => Some((76, 80)),
        _ => None,
    }
}

/// Checks whether `target_level` falls within inclusive `[min_level, max_level]`.
#[inline]
pub const fn target_level_range_holds(target_level: i32, min_level: i32, max_level: i32) -> bool {
    target_level >= min_level && target_level <= max_level
}

/// Returns the required caster sex (`0` male, `1` female) for `check_sex`.
#[inline]
pub const fn required_sex_for_skill(skill_id: i32) -> Option<i32> {
    match skill_id {
        2134 | 2135 => Some(1),
        _ => None,
    }
}

/// Returns `true` when `(skill_id, level)` requires the target to share the
/// caster's clan (`target_my_pledge`).
#[inline]
pub const fn target_my_pledge_for_skill(skill_id: i32, level: i32) -> bool {
    skill_id == 7005 && level == 4
}

/// Checks whether `actor_clan_id` and `target_clan_id` represent members of the
/// same clan (`target_my_pledge`).
#[inline]
pub const fn is_same_pledge(actor_clan_id: i64, target_clan_id: i64) -> bool {
    actor_clan_id > 0 && actor_clan_id == target_clan_id
}

/// Returns `true` when `skill_id` requires a siege-hammer target (`op_siege_hammer`).
#[inline]
pub const fn requires_siege_hammer_target(skill_id: i32) -> bool {
    skill_id == 325
}

/// Returns `true` when an NPC's race matches siege weaponry (`op_siege_hammer`).
#[inline]
pub fn is_siege_hammer_npc_race(race: &str) -> bool {
    race.eq_ignore_ascii_case("siege_weapon")
}

/// Canonical C4 `op_not_territory` polygons shared by the 12 player/item
/// escape and recall skills (`1050, 1255, 2013, 2036, 2040, 2041, 2099, 2100,
/// 2177, 2178, 2213, 2214`).
const ESCAPE_RESTRICTED_TERRITORIES: &[(&[(i32, i32)], i32, i32)] = &[
    (
        &[
            (-115727, -251652),
            (-113365, -251655),
            (-113365, -248191),
            (-115727, -248194),
        ],
        -3050,
        -2850,
    ),
    (
        &[
            (-116299, -251426),
            (-115745, -251426),
            (-115745, -250840),
            (-116296, -250840),
        ],
        -3049,
        -2849,
    ),
    (
        &[
            (-113350, -251408),
            (-112797, -251407),
            (-112798, -250855),
            (-113353, -250857),
        ],
        -3053,
        -2853,
    ),
];

/// Returns `true` when `skill_id` carries the canonical C4 `op_not_territory`
/// restriction blocking escape and recall skills inside restricted territories.
#[inline]
pub const fn has_escape_not_territory_cond(skill_id: i32) -> bool {
    matches!(
        skill_id,
        1050 | 1255 | 2013 | 2036 | 2040 | 2041 | 2099 | 2100 | 2177 | 2178 | 2213 | 2214
    )
}

/// Returns `true` when `(x, y, z)` lies inside any canonical C4
/// `op_not_territory` escape-restricted polygon (inclusive Z range).
pub fn is_in_escape_restricted_territory(x: i32, y: i32, z: i32) -> bool {
    ESCAPE_RESTRICTED_TERRITORIES.iter().any(|&(poly, min_z, max_z)| {
        if z < min_z || z > max_z || poly.len() < 3 {
            return false;
        }
        let mut inside = false;
        let mut j = poly.len() - 1;
        for i in 0..poly.len() {
            let (xi, yi) = (f64::from(poly[i].0), f64::from(poly[i].1));
            let (xj, yj) = (f64::from(poly[j].0), f64::from(poly[j].1));
            let (px, py) = (f64::from(x), f64::from(y));
            let crosses_y = (yi > py) != (yj > py);
            if crosses_y && px < (xj - xi) * (py - yi) / (yj - yi) + xi {
                inside = !inside;
            }
            j = i;
        }
        inside
    })
}

/// Failure descriptor returned by [`evaluate_active_skill_requirements`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillRequirementFailure {
    pub reason: &'static str,
    pub message: String,
}

/// Evaluates active-skill cast requirements in C4 `Attack.skillUseConditionFailure` order
/// (reagent/material checks run before weapon/shield/standing/HP% checks).
pub fn evaluate_active_skill_requirements(
    state: &SkillRequirementState,
    req: &SkillRequirementInput,
) -> Option<SkillRequirementFailure> {
    if let Some(hp_cost) = req.hp_cost {
        if hp_cost > 0.0 && state.is_summon && state.hp <= hp_cost {
            return Some(SkillRequirementFailure {
                reason: "hp_cost",
                message: "Not enough HP.".to_string(),
            });
        }
    }
    if state.mounted && !req.spell && state.skill_id != Some(MOUNTED_EXEMPT_SKILL_ID) {
        return Some(SkillRequirementFailure {
            reason: "mounted",
            message: "Physical skills cannot be used while riding a strider.".to_string(),
        });
    }
    if req.summon && !state.summon_valid {
        return Some(SkillRequirementFailure {
            reason: "summon",
            message: "Cannot use summon skill.".to_string(),
        });
    }
    if req.generic_reagent && req.item_count > 0 && state.item_count < req.item_count {
        return Some(SkillRequirementFailure {
            reason: "items",
            message: "Not enough required items.".to_string(),
        });
    }
    if req.create_item_material && req.material_count > 0 && state.material_count < req.material_count {
        return Some(SkillRequirementFailure {
            reason: "material",
            message: "Not enough required items.".to_string(),
        });
    }
    let required_charges = req.charges.max(0);
    if required_charges > state.charges.max(0) {
        return Some(SkillRequirementFailure {
            reason: "charges",
            message: "Not enough charges.".to_string(),
        });
    }
    if let Some(mask) = req.weapons_allowed {
        if mask != 0 && (mask & state.weapon_mask) == 0 {
            return Some(SkillRequirementFailure {
                reason: "weapon",
                message: "Incorrect weapon.".to_string(),
            });
        }
    }
    if req.shield && !state.has_shield {
        return Some(SkillRequirementFailure {
            reason: "shield",
            message: "A shield must be equipped.".to_string(),
        });
    }
    if req.standing && state.seated {
        return Some(SkillRequirementFailure {
            reason: "standing",
            message: "Cannot use while sitting.".to_string(),
        });
    }
    if let Some(at_most) = req.hp_percent_at_most {
        if state.max_hp > 0.0 && state.hp / state.max_hp * 100.0 > at_most {
            return Some(SkillRequirementFailure {
                reason: "hp_percent",
                message: format!(
                    "Can only be used when one's own remaining HP is {at_most}% or less."
                ),
            });
        }
    }
    if req.clan_leader && !state.clan_leader {
        return Some(SkillRequirementFailure {
            reason: "clan_leader",
            message: "Only a clan leader can use this skill.".to_string(),
        });
    }
    if req.elemental_seeds && !state.elemental_seeds {
        return Some(SkillRequirementFailure {
            reason: "elemental_seeds",
            message: "Proper elemental seeds required.".to_string(),
        });
    }
    if req.night && !state.is_night {
        return Some(SkillRequirementFailure {
            reason: "night",
            message: "Can only be used at night.".to_string(),
        });
    }
    if req.siege_attacker && !state.siege_attacker {
        return Some(SkillRequirementFailure {
            reason: "siege_attacker",
            message: "Can only be used by siege attackers.".to_string(),
        });
    }
    if req.not_territory && state.in_restricted_territory {
        return Some(SkillRequirementFailure {
            reason: "not_territory",
            message: "You cannot use this skill in this area.".to_string(),
        });
    }
    if req.require_wyvern && !state.on_wyvern {
        return Some(SkillRequirementFailure {
            reason: "wyvern",
            message: "Can only be used while riding a wyvern.".to_string(),
        });
    }
    if let Some(sex) = req.required_sex {
        if state.actor_sex != sex {
            return Some(SkillRequirementFailure {
                reason: "sex",
                message: "Your gender cannot use this item.".to_string(),
            });
        }
    }
    if let Some(requires_chaotic) = req.alignment_chaotic {
        if !alignment_satisfied(requires_chaotic, state.actor_karma) {
            return Some(SkillRequirementFailure {
                reason: "alignment",
                message: "You cannot use this skill with your current alignment.".to_string(),
            });
        }
    }
    if let Some(home_req) = req.home {
        if !home_requirement_satisfied(home_req, state.has_castle, state.has_clan_hall) {
            return Some(SkillRequirementFailure {
                reason: "home",
                message: "Your clan does not own the required residence.".to_string(),
            });
        }
    }
    if let Some((min_lv, max_lv)) = req.level_range {
        if !target_level_range_holds(state.target_level, min_lv, max_lv) {
            return Some(SkillRequirementFailure {
                reason: "level_range",
                message: format!(
                    "Can only be used by characters between levels {min_lv} and {max_lv}."
                ),
            });
        }
    }
    if req.target_my_pledge && !is_same_pledge(state.actor_clan_id, state.target_clan_id) {
        return Some(SkillRequirementFailure {
            reason: "target_my_pledge",
            message: "Can only be used on a member of your clan.".to_string(),
        });
    }
    if req.firecracker_clearance && !state.firecracker_open_sky {
        return Some(SkillRequirementFailure {
            reason: "firecracker",
            message: "You cannot use a firecracker here.".to_string(),
        });
    }
    None
}

/// Compute the next charge count after adding `amount` charges with optional `max_charges` cap (`0` = uncapped).
#[inline]
pub fn next_charge_add(current: i32, amount: i32, max_charges: i32) -> i32 {
    let previous = current.max(0);
    let increment = amount.max(0);
    let cap = max_charges.max(0);
    if cap > 0 {
        previous.saturating_add(increment).min(cap)
    } else {
        previous.saturating_add(increment)
    }
}

/// Attempt to consume `amount` charges; returns `(allowed, next_charges)`.
#[inline]
pub fn next_charge_consume(current: i32, amount: i32) -> (bool, i32) {
    let previous = current.max(0);
    let required = amount.max(0);
    if previous < required {
        (false, previous)
    } else {
        (true, previous - required)
    }
}

/// Match one active effect against a C4 cleanse rule entry (`skillId` or `category`/`key`, plus optional inclusive `maxLevel`).
#[inline]
pub fn cleanse_matches(
    effect_key: &str,
    effect_category: &str,
    effect_skill_id: i32,
    effect_level: i32,
    rule_category: Option<&str>,
    rule_skill_id: Option<i32>,
    rule_max_level: Option<i32>,
) -> bool {
    if !rule_max_level.is_none_or(|max| effect_level <= max) {
        return false;
    }
    if let Some(skill_id) = rule_skill_id {
        return effect_skill_id == skill_id;
    }
    match rule_category {
        Some(category) => effect_key == category || effect_category == category,
        None => false,
    }
}

/// Selects the last entry in `levels` whose `p_level(item) <= target_level` (zero-allocation).
#[inline]
pub fn select_tree_skill_by<T>(
    levels: &[T],
    target_level: i32,
    p_level: impl Fn(&T) -> i32,
) -> Option<&T> {
    levels.iter().rfind(|item| p_level(item) <= target_level)
}

/// Selects the last `(p_level, requested_level)` entry whose `p_level <= target_level`.
#[inline]
pub fn select_tree_skill_level(levels: &[(i32, i32)], target_level: i32) -> Option<(i32, i32)> {
    select_tree_skill_by(levels, target_level, |&(p_lv, _)| p_lv).copied()
}

/// Non-downgrading skill-upsert check: returns `true` only when `resolved_level > stored_level`.
#[inline]
pub fn should_upsert_skill_level(stored_level: i32, resolved_level: i32) -> bool {
    resolved_level > stored_level
}

// ---------------------------------------------------------------------------
// Cancel / Bane / Negate selection (C4Spec/Skills.lean)
// ---------------------------------------------------------------------------

/// C4 Cancel/Dispel base rate by buff level: `clamp(100 - level * 5, 25, 75)`.
#[inline]
pub fn cancel_rate(level: i64) -> f64 {
    let lv = level.max(0) as f64;
    (100.0 - lv * 5.0).clamp(25.0, 75.0)
}

/// C4 per-effect dispel chance respecting `magic_level == -1` immunity
/// unless `base_prob >= 100.0`.
#[inline]
pub fn c4_dispel_effect_chance(
    caster_magic_level: i64,
    target_effect_magic_level: i64,
    base_prob: f64,
    remaining_sec: f64,
) -> f64 {
    if target_effect_magic_level == -1 {
        return if base_prob.is_finite() && base_prob >= 100.0 {
            100.0
        } else {
            0.0
        };
    }
    if !base_prob.is_finite() || base_prob <= 0.0 {
        return 0.0;
    }
    if base_prob >= 100.0 {
        return 100.0;
    }
    let d_lv = (caster_magic_level - target_effect_magic_level) as f64;
    let time_bonus = if remaining_sec.is_finite() && remaining_sec > 0.0 {
        (remaining_sec / 120.0).min(15.0)
    } else {
        0.0
    };
    (base_prob + d_lv * 2.0 + time_bonus).clamp(25.0, 75.0)
}

/// `C4Spec.Skills.baneRate`: `clamp(180 / (1 + level), 40, 95)`.
#[inline]
pub fn bane_rate(level: i64) -> f64 {
    let lv = level.max(0) as f64;
    (180.0 / (1.0 + lv)).clamp(40.0, 95.0)
}

/// Minimal effect metadata used by pure bane/cancel/negate selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CleanEffectEntry<'a> {
    pub key: &'a str,
    pub category: &'a str,
    pub stack_family: Option<&'a str>,
    pub kind_type: &'a str,
    pub level: i64,
    pub magic_level: i64,
    pub dispellable: bool,
    pub debuff: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CleanAttempt<'a> {
    pub key: &'a str,
    pub level: i64,
    pub rate: f64,
    pub roll: f64,
    pub hit: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CleanSelection<'a> {
    pub removed: Vec<&'a str>,
    pub kept: Vec<&'a str>,
    pub attempts: Vec<CleanAttempt<'a>>,
    pub rate: f64,
}

/// Pure C4 cleanse skill-type check (`cleanse` | `healCleanse`).
#[inline]
pub fn is_cleanse_skill_type(skill_type: &str) -> bool {
    matches!(skill_type, "cleanse" | "healCleanse")
}

/// Pure C4 heal-cleanse predicate (`skill.heal`): returns `true` for `healCleanse`.
#[inline]
pub fn skill_type_cleanses_before_heal(skill_type: &str) -> bool {
    skill_type == "healCleanse"
}

/// Pure bane selection: removes dispellable non-debuff effects matching `family`
/// when `roll * 100 < bane_rate(level)`. Uses one shared `roll` across the family
/// (matching the C4 bane oracle contract).
pub fn select_bane_effects<'a>(
    effects: &[CleanEffectEntry<'a>],
    family: &str,
    level: i64,
    roll: f64,
) -> CleanSelection<'a> {
    let rate = bane_rate(level);
    let hit = roll.is_finite() && roll * 100.0 < rate;
    let mut removed = Vec::new();
    let mut kept = Vec::new();
    for e in effects {
        let candidate = !e.debuff && e.dispellable && e.stack_family == Some(family);
        if candidate && hit {
            removed.push(e.key);
        } else {
            kept.push(e.key);
        }
    }
    CleanSelection {
        removed,
        kept,
        attempts: Vec::new(),
        rate,
    }
}

/// Pure cancel selection: rolls each dispellable non-debuff effect against
/// `cancel_rate(e.level)` in order, skipping `magic_level == -1` immune buffs
/// and stopping when `max_cancelled > 0` hits reach the cap.
pub fn select_cancel_effects<'a>(
    effects: &[CleanEffectEntry<'a>],
    max_cancelled: usize,
    rolls: &[f64],
    landed: bool,
) -> CleanSelection<'a> {
    select_cancel_effects_with_prob(effects, max_cancelled, rolls, landed, 0.0)
}

/// Like [`select_cancel_effects`], but allows `base_prob >= 100.0` to override
/// `magic_level == -1` immunity.
pub fn select_cancel_effects_with_prob<'a>(
    effects: &[CleanEffectEntry<'a>],
    max_cancelled: usize,
    rolls: &[f64],
    landed: bool,
    base_prob: f64,
) -> CleanSelection<'a> {
    select_cancel_effects_with_vuln(effects, max_cancelled, rolls, landed, base_prob, 1.0)
}

/// Variant of [`select_cancel_effects_with_prob`] applying the defender's
/// `cancelVuln` multiplier (e.g. Touch of Life 341 = `0.4`) to each candidate
/// buff's cancel chance before comparing against `rolls`.
pub fn select_cancel_effects_with_vuln<'a>(
    effects: &[CleanEffectEntry<'a>],
    max_cancelled: usize,
    rolls: &[f64],
    landed: bool,
    base_prob: f64,
    cancel_vuln_mul: f64,
) -> CleanSelection<'a> {
    if !landed {
        return CleanSelection {
            removed: Vec::new(),
            kept: effects.iter().map(|e| e.key).collect(),
            attempts: Vec::new(),
            rate: 0.0,
        };
    }
    let override_immune = base_prob.is_finite() && base_prob >= 100.0;
    let vuln = if cancel_vuln_mul.is_finite() {
        cancel_vuln_mul.max(0.0)
    } else {
        1.0
    };
    let mut removed = Vec::new();
    let mut kept = Vec::new();
    let mut attempts = Vec::new();
    let mut roll_idx = 0usize;
    let mut capped = false;
    for e in effects {
        let immune = e.magic_level == -1 && !override_immune;
        let candidate = !e.debuff && e.dispellable && !immune;
        if candidate && !capped {
            let base_rate = if override_immune {
                100.0
            } else {
                cancel_rate(e.level)
            };
            let rate = (base_rate * vuln).clamp(0.0, 100.0);
            let roll = rolls.get(roll_idx).copied().unwrap_or(1.0);
            roll_idx += 1;
            let hit = roll.is_finite() && roll * 100.0 < rate;
            attempts.push(CleanAttempt {
                key: e.key,
                level: e.level,
                rate,
                roll,
                hit,
            });
            if hit {
                removed.push(e.key);
                if max_cancelled > 0 && removed.len() >= max_cancelled {
                    capped = true;
                }
            } else {
                kept.push(e.key);
            }
        } else {
            kept.push(e.key);
        }
    }
    CleanSelection {
        removed,
        kept,
        attempts,
        rate: 0.0,
    }
}

fn infer_negate_type(e: &CleanEffectEntry<'_>) -> String {
    if e.kind_type.eq_ignore_ascii_case("debuff") || e.debuff {
        let cat = if e.category.is_empty() {
            e.key
        } else {
            e.category
        };
        cat.to_ascii_uppercase()
    } else {
        "BUFF".to_string()
    }
}

/// Pure negate matching (`C4Spec.Skills.negateMatches`), gating on slot level (`e.level <= negate_power`).
pub fn select_negate_effects<'a>(
    effects: &[CleanEffectEntry<'a>],
    negate_stats: &[&str],
    negate_power: i64,
    landed: bool,
) -> CleanSelection<'a> {
    if !landed {
        return CleanSelection {
            removed: Vec::new(),
            kept: effects.iter().map(|e| e.key).collect(),
            attempts: Vec::new(),
            rate: 0.0,
        };
    }
    let upper: Vec<String> = negate_stats.iter().map(|s| s.to_ascii_uppercase()).collect();
    let mut removed = Vec::new();
    let mut kept = Vec::new();
    for e in effects {
        let cat = if e.category.is_empty() {
            e.key.to_ascii_uppercase()
        } else {
            e.category.to_ascii_uppercase()
        };
        let ntype = infer_negate_type(e);
        let type_match = upper.contains(&ntype)
            || upper.contains(&cat)
            || (upper.iter().any(|u| u == "STUN") && cat == "SHOCK")
            || (upper.iter().any(|u| u == "MUTE")
                && (cat == "PHYSICAL_MUTE" || cat == "MAGIC_MUTE"));
        let power_ok = negate_power <= 0 || e.level <= negate_power;
        if e.dispellable && type_match && power_ok {
            removed.push(e.key);
        } else {
            kept.push(e.key);
        }
    }
    CleanSelection {
        removed,
        kept,
        attempts: Vec::new(),
        rate: 0.0,
    }
}

// ---------------------------------------------------------------------------
// Heal / Aggro / Area-Party targets (C4Spec/SkillTargets.lean)
// ---------------------------------------------------------------------------

#[inline]
fn js_round_local(x: f64) -> f64 {
    if !x.is_finite() {
        return 0.0;
    }
    if x == 0.0 || (-0.5..0.0).contains(&x) {
        0.0
    } else {
        let f = x.floor();
        if x - f >= 0.5 {
            f + 1.0
        } else {
            f
        }
    }
}

/// Applies `gainHpMul` multiplier to a non-static heal power.
#[inline]
pub fn calc_heal_with_gain_mul(power: f64, gain_hp_mul: f64) -> f64 {
    if !power.is_finite() || power <= 0.0 {
        return 0.0;
    }
    let mul = if gain_hp_mul.is_finite() && gain_hp_mul > 0.0 {
        gain_hp_mul
    } else {
        1.0
    };
    js_round_local(power * mul)
}

/// C4 `healPercent`: `Math.round(maxHp * pct / 100)`.
#[inline]
pub fn calc_heal_percent(max_hp: f64, pct: f64) -> f64 {
    if !max_hp.is_finite() || !pct.is_finite() || max_hp <= 0.0 || pct <= 0.0 {
        return 0.0;
    }
    js_round_local((max_hp * pct) / 100.0)
}

/// Clamps `hp + heal` to `[0, max_hp]`.
#[inline]
pub fn calc_heal_clamped(hp: f64, max_hp: f64, power: f64) -> f64 {
    let safe_max = if max_hp.is_finite() && max_hp > 0.0 {
        max_hp
    } else {
        0.0
    };
    let safe_hp = if hp.is_finite() { hp } else { 0.0 };
    let safe_power = if power.is_finite() && power > 0.0 {
        power
    } else {
        0.0
    };
    (safe_hp + safe_power).clamp(0.0, safe_max)
}

/// `C4Spec.SkillTargets.aggroHate`: `floor(150 * points / (npc_level + 7))`,
/// clamped to `[0, i64::MAX]`.
#[inline]
pub fn aggro_hate_for_skill(points: i64, npc_level: i64) -> i64 {
    if points <= 0 {
        return 0;
    }
    let denom = npc_level.max(0).saturating_add(7);
    let raw = i128::from(points) * 150 / i128::from(denom);
    raw.clamp(0, i128::from(i64::MAX)) as i64
}

/// `C4Spec.SkillTargets.aggroReduce`: `reduce == 0` removes all aggro; else saturating subtract.
#[inline]
pub fn aggro_reduce_amount(current: i64, reduce: i64) -> i64 {
    if reduce <= 0 {
        0
    } else {
        current.saturating_sub(reduce).max(0)
    }
}

/// Checks whether active elemental seeds satisfy `required` (e.g. `[("various", 2)]`
/// for Aura Symphony 1288 or `[("fire", 2)]` for Inferno 1289).
pub fn elemental_seeds_satisfied(
    seeds: &[(String, u64)],
    now_ms: u64,
    required: &[(&str, i32)],
) -> bool {
    if required.is_empty() {
        return true;
    }
    let live: Vec<&str> = seeds
        .iter()
        .filter(|(_, exp)| *exp > now_ms)
        .map(|(elem, _)| elem.as_str())
        .collect();
    for &(elem, need_raw) in required {
        let need = need_raw.max(0) as usize;
        if need == 0 {
            continue;
        }
        if elem.eq_ignore_ascii_case("various") {
            let mut distinct: Vec<&str> = Vec::new();
            for s in &live {
                if !distinct.iter().any(|d| d.eq_ignore_ascii_case(s)) {
                    distinct.push(s);
                }
            }
            if distinct.len() < need {
                return false;
            }
        } else {
            let count = live.iter().filter(|s| s.eq_ignore_ascii_case(elem)).count();
            if count < need {
                return false;
            }
        }
    }
    true
}

/// Consumes live elemental seeds matching `required` and drops expired seeds.
pub fn consume_elemental_seeds(
    seeds: &mut Vec<(String, u64)>,
    now_ms: u64,
    required: &[(&str, i32)],
) {
    seeds.retain(|(_, exp)| *exp > now_ms);
    if required.is_empty() {
        return;
    }
    for &(elem, need_raw) in required {
        let mut need = need_raw.max(0) as usize;
        if need == 0 {
            continue;
        }
        if elem.eq_ignore_ascii_case("various") {
            let mut seen: Vec<String> = Vec::new();
            let mut kept: Vec<(String, u64)> = Vec::with_capacity(seeds.len());
            for (name, exp) in seeds.drain(..) {
                let lower = name.to_ascii_lowercase();
                if need > 0 && !seen.contains(&lower) {
                    seen.push(lower);
                    need -= 1;
                } else {
                    kept.push((name, exp));
                }
            }
            *seeds = kept;
        } else {
            let mut kept: Vec<(String, u64)> = Vec::with_capacity(seeds.len());
            for (name, exp) in seeds.drain(..) {
                if need > 0 && name.eq_ignore_ascii_case(elem) {
                    need -= 1;
                } else {
                    kept.push((name, exp));
                }
            }
            *seeds = kept;
        }
    }
}

/// Actor candidate for pure area/party/front_area skill target selection.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TargetCandidate {
    pub id: i64,
    pub x: f64,
    pub y: f64,
    pub party: bool,
    pub enemy: bool,
    pub alive: bool,
}

/// Selects matching skill target ids for `area`, `party`, and `front_area`.
pub fn select_skill_targets(
    kind: &str,
    radius: f64,
    caster_x: f64,
    caster_y: f64,
    caster_heading_rad: f64,
    actors: &[TargetCandidate],
) -> Vec<i64> {
    let r = if radius.is_finite() && radius > 0.0 {
        radius
    } else {
        0.0
    };
    let r_sq = r * r;
    let fx = caster_heading_rad.cos();
    let fy = caster_heading_rad.sin();
    let mut out = Vec::new();
    for a in actors {
        if !a.alive {
            continue;
        }
        let dx = a.x - caster_x;
        let dy = a.y - caster_y;
        if !dx.is_finite() || !dy.is_finite() {
            continue;
        }
        let dist_sq = dx * dx + dy * dy;
        let in_range = r <= 0.0 || dist_sq <= r_sq;
        let matched = match kind {
            "area" => a.enemy && in_range,
            "party" => a.party && in_range,
            "front_area" => a.enemy && in_range && (dx * fx + dy * fy) >= 0.0,
            _ => false,
        };
        if matched {
            out.push(a.id);
        }
    }
    out
}


/// Weighted arrow output for `Quiver of Arrow: Grade A` (skill 323):
/// C4 distributes 450 (30%), 900 (50%), and 1800 (20%) Mithril Arrows.
#[inline]
pub fn quiver_grade_a_arrow_count(roll_0_1: f64) -> i64 {
    let r = if roll_0_1.is_finite() {
        roll_0_1.clamp(0.0, 0.999_999_999)
    } else {
        0.0
    };
    if r < 0.30 {
        450
    } else if r < 0.80 {
        900
    } else {
        1800
    }
}

/// Counts distinct active elemental seeds (`seed_of_fire`, `seed_of_water`,
/// `seed_of_wind`) for elemental symphony cast conditions (e.g. skill 1288).
pub fn count_elemental_seeds<'a, I>(effect_keys: I) -> usize
where
    I: IntoIterator<Item = &'a str>,
{
    let mut fire = false;
    let mut water = false;
    let mut wind = false;
    for key in effect_keys {
        match key {
            "seed_of_fire" => fire = true,
            "seed_of_water" => water = true,
            "seed_of_wind" => wind = true,
            _ => {}
        }
    }
    usize::from(fire) + usize::from(water) + usize::from(wind)
}

/// Evaluates `Unlock` (skill 27) against a door chance percentage in `[0, 100]`
/// and a uniform roll in `[0, 100)`.
#[inline]
pub fn unlock_door_succeeds(chance_pct: f64, roll_0_100: f64) -> bool {
    if !chance_pct.is_finite() || chance_pct <= 0.0 {
        return false;
    }
    if chance_pct >= 100.0 {
        return true;
    }
    roll_0_100.is_finite() && roll_0_100 >= 0.0 && roll_0_100 < chance_pct
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn charge_add_and_consume_match_c4_bounds() {
        assert_eq!(next_charge_add(0, 1, 0), 1);
        assert_eq!(next_charge_add(3, 1, 5), 4);
        assert_eq!(next_charge_add(5, 1, 5), 5);
        assert_eq!(next_charge_add(5, 1, 0), 6);
        assert_eq!(next_charge_add(-2, 1, 0), 1);

        assert_eq!(next_charge_consume(3, 2), (true, 1));
        assert_eq!(next_charge_consume(1, 2), (false, 1));
        assert_eq!(next_charge_consume(0, 0), (true, 0));
    }

    #[test]
    fn cleanse_matches_by_skill_id_category_and_max_level() {
        assert!(cleanse_matches("stun", "stun", 100, 1, Some("stun"), None, None));
        assert!(!cleanse_matches("poison", "poison", 101, 2, Some("stun"), None, None));
        assert!(cleanse_matches("x", "poison", 4082, 3, None, Some(4082), None));
        assert!(cleanse_matches("poison", "poison", 101, 3, Some("poison"), None, Some(3)));
        assert!(!cleanse_matches("poison", "poison", 101, 4, Some("poison"), None, Some(3)));
        assert!(!cleanse_matches("poison", "poison", 101, 1, None, None, None));
    }

    #[test]
    fn tree_skill_selection_and_non_downgrade_match_c4() {
        let levels = [(1, 1), (5, 3), (10, 6), (15, 9)];
        assert_eq!(select_tree_skill_level(&levels, 0), None);
        assert_eq!(select_tree_skill_level(&levels, 1), Some((1, 1)));
        assert_eq!(select_tree_skill_level(&levels, 7), Some((5, 3)));
        assert_eq!(select_tree_skill_level(&levels, 40), Some((15, 9)));
        assert!(!should_upsert_skill_level(9, 6));
        assert!(!should_upsert_skill_level(6, 6));
        assert!(should_upsert_skill_level(2, 6));
    }

    #[test]
    fn active_requirements_order_and_reagent_outcomes() {
        assert_eq!(clear_charges_state(), (0, 0));
        assert!(should_consume_skill_items("damage"));
        assert!(should_consume_skill_items("healPercent"));
        assert!(!should_consume_skill_items("heal"));
        assert_eq!(resolve_skill_reagent_outcome("damage", true, 7, 3, true), (3, 4));
        assert_eq!(resolve_skill_reagent_outcome("damage", false, 7, 3, true), (0, 7));
        assert_eq!(resolve_skill_reagent_outcome("heal", true, 7, 0, false), (0, 7));
        assert_eq!(resolve_create_item_outcome(true, 5, 3, 10), (true, 3, 10, 0));
        assert_eq!(resolve_create_item_outcome(false, 2, 3, 10), (false, 0, 0, 0));

        // Positive: items checked before weapon mask.
        let st = SkillRequirementState {
            hp: 500.0,
            item_count: 0,
            weapon_mask: 32,
            ..SkillRequirementState::default()
        };
        let req = SkillRequirementInput {
            generic_reagent: true,
            item_count: 1,
            weapons_allowed: Some(4),
            ..SkillRequirementInput::default()
        };
        let err = evaluate_active_skill_requirements(&st, &req).expect("items fail");
        assert_eq!(err.reason, "items");

        // Negative control: mounted exempt for spell and skill 325.
        let mounted_spell = SkillRequirementState {
            hp: 500.0,
            mounted: true,
            ..SkillRequirementState::default()
        };
        assert_eq!(
            evaluate_active_skill_requirements(
                &mounted_spell,
                &SkillRequirementInput {
                    spell: true,
                    ..SkillRequirementInput::default()
                }
            ),
            None
        );
        let mounted_325 = SkillRequirementState {
            hp: 500.0,
            mounted: true,
            skill_id: Some(325),
            ..SkillRequirementState::default()
        };
        assert_eq!(
            evaluate_active_skill_requirements(&mounted_325, &SkillRequirementInput::default()),
            None
        );
        assert_eq!(
            evaluate_active_skill_requirements(&mounted_spell, &SkillRequirementInput::default())
                .map(|e| e.reason),
            Some("mounted")
        );

        // Summon HP cost vs non-summon.
        assert_eq!(
            evaluate_active_skill_requirements(
                &SkillRequirementState {
                    hp: 100.0,
                    is_summon: true,
                    ..SkillRequirementState::default()
                },
                &SkillRequirementInput {
                    hp_cost: Some(100.0),
                    ..SkillRequirementInput::default()
                }
            )
            .map(|e| e.reason),
            Some("hp_cost")
        );
        assert_eq!(
            evaluate_active_skill_requirements(
                &SkillRequirementState {
                    hp: 50.0,
                    is_summon: false,
                    ..SkillRequirementState::default()
                },
                &SkillRequirementInput {
                    hp_cost: Some(100.0),
                    ..SkillRequirementInput::default()
                }
            ),
            None
        );
    }

    #[test]
    fn apply_give_sp_rounds_and_saturates() {
        assert_eq!(apply_give_sp(100, 500.0), (500, 600));
        assert_eq!(apply_give_sp(10, 2.5), (3, 13));
        assert_eq!(apply_give_sp(10, -0.5), (0, 10));
        assert_eq!(apply_give_sp(10, 0.49999999999999994), (0, 10));
        assert_eq!(apply_give_sp(10, f64::NAN), (0, 10));
        assert_eq!(apply_give_sp(10, f64::INFINITY), (0, 10));
        assert_eq!(apply_give_sp(i64::MAX - 5, 100.0), (100, i64::MAX));
    }

    #[test]
    fn cancel_rate_and_dispel_chance_boundaries() {
        assert_eq!(cancel_rate(-1), 75.0);
        assert_eq!(cancel_rate(0), 75.0);
        assert_eq!(cancel_rate(5), 75.0);
        assert_eq!(cancel_rate(6), 70.0);
        assert_eq!(cancel_rate(10), 50.0);
        assert_eq!(cancel_rate(15), 25.0);
        assert_eq!(cancel_rate(20), 25.0);

        // magic_level == -1 immunity requires finite base_prob >= 100.
        assert_eq!(c4_dispel_effect_chance(70, -1, 99.0, 60.0), 0.0);
        assert_eq!(c4_dispel_effect_chance(70, -1, f64::INFINITY, 60.0), 0.0);
        assert_eq!(c4_dispel_effect_chance(70, -1, 100.0, 0.0), 100.0);

        // Non-immune base_prob guards and >= 100 override.
        assert_eq!(c4_dispel_effect_chance(70, 50, f64::NAN, 60.0), 0.0);
        assert_eq!(c4_dispel_effect_chance(70, 50, 0.0, 60.0), 0.0);
        assert_eq!(c4_dispel_effect_chance(70, 50, -5.0, 60.0), 0.0);
        assert_eq!(c4_dispel_effect_chance(70, 50, 100.0, 0.0), 100.0);
        assert_eq!(c4_dispel_effect_chance(70, 50, 120.0, 0.0), 100.0);

        // Level delta + remaining time bonus + clamp [25, 75].
        assert_eq!(c4_dispel_effect_chance(60, 50, 30.0, 0.0), 50.0);
        assert_eq!(c4_dispel_effect_chance(60, 50, 30.0, -120.0), 50.0);
        assert_eq!(c4_dispel_effect_chance(60, 50, 30.0, f64::NAN), 50.0);
        assert_eq!(c4_dispel_effect_chance(60, 50, 30.0, 120.0), 51.0);
        assert_eq!(c4_dispel_effect_chance(60, 50, 30.0, 3600.0), 65.0);
        assert_eq!(c4_dispel_effect_chance(30, 70, 30.0, 0.0), 25.0);
        assert_eq!(c4_dispel_effect_chance(80, 30, 30.0, 0.0), 75.0);
    }

    #[test]
    fn select_cancel_effects_with_prob_rules_and_caps() {
        let e = |key: &'static str, level: i64, magic_level: i64, dispellable: bool, debuff: bool| {
            CleanEffectEntry {
                key,
                category: "",
                stack_family: None,
                kind_type: if debuff { "debuff" } else { "buff" },
                level,
                magic_level,
                dispellable,
                debuff,
            }
        };
        let list = [
            e("debuff", 10, 50, true, true),
            e("locked", 10, 50, false, false),
            e("immune", 10, -1, true, false),
            e("b1", 10, 50, true, false),
            e("b2", 10, 50, true, false),
        ];

        // Not landed keeps everything with zero attempts.
        let missed = select_cancel_effects_with_prob(&list, 0, &[0.0, 0.0, 0.0], false, 100.0);
        assert!(missed.removed.is_empty());
        assert!(missed.attempts.is_empty());
        assert_eq!(missed.kept.len(), 5);

        // base_prob < 100 skips debuff, non-dispellable, and magic_level == -1.
        // b1 hits (0.49 * 100 < 50), b2 misses at exact boundary (0.5 * 100 == 50).
        let res = select_cancel_effects_with_prob(&list, 0, &[0.49, 0.50], true, 99.0);
        assert_eq!(res.removed, vec!["b1"]);
        assert_eq!(res.kept, vec!["debuff", "locked", "immune", "b2"]);
        assert_eq!(res.attempts.len(), 2);
        assert!(res.attempts[0].hit);
        assert!(!res.attempts[1].hit);

        // Non-finite roll misses; roll_idx increments across candidates.
        let nan_roll = select_cancel_effects_with_prob(&list, 0, &[f64::NAN, 0.1], true, 0.0);
        assert_eq!(nan_roll.removed, vec!["b2"]);
        assert_eq!(nan_roll.attempts.len(), 2);

        // Missing rolls default to 1.0 (miss).
        let short_rolls = select_cancel_effects_with_prob(&list, 0, &[], true, 0.0);
        assert!(short_rolls.removed.is_empty());
        assert_eq!(short_rolls.attempts.len(), 2);

        // base_prob >= 100 overrides magic_level == -1 with rate 100; max_cancelled=1 stops early.
        let cap1 = select_cancel_effects_with_prob(&list, 1, &[0.99, 0.0], true, 100.0);
        assert_eq!(cap1.removed, vec!["immune"]);
        assert_eq!(cap1.attempts.len(), 1);
        assert_eq!(cap1.attempts[0].rate, 100.0);
        assert_eq!(cap1.kept, vec!["debuff", "locked", "b1", "b2"]);

        // Non-finite base_prob does NOT override immunity.
        let inf_prob = select_cancel_effects_with_prob(&list, 0, &[0.0, 0.0], true, f64::INFINITY);
        assert_eq!(inf_prob.removed, vec!["b1", "b2"]);
        assert!(inf_prob.kept.contains(&"immune"));

        // max_cancelled=2 stops after 2 removals.
        let cap2 = select_cancel_effects_with_prob(&list, 2, &[0.0, 0.0, 0.0], true, 100.0);
        assert_eq!(cap2.removed, vec!["immune", "b1"]);
        assert_eq!(cap2.kept, vec!["debuff", "locked", "b2"]);
        assert_eq!(cap2.attempts.len(), 2);

        // cancelVuln=0.4 (Touch of Life 341) scales both cancel_rate(level) and base_prob>=100.
        let b1_rate = cancel_rate(2);
        let vuln_miss = select_cancel_effects_with_vuln(&list, 0, &[b1_rate * 0.6 / 100.0, 0.99], true, 0.0, 0.4);
        assert!(vuln_miss.removed.is_empty(), "0.4 cancelVuln must resist roll at 60% of base rate");
        let base_hit = select_cancel_effects_with_vuln(&list, 0, &[b1_rate * 0.6 / 100.0, 0.99], true, 0.0, 1.0);
        assert_eq!(base_hit.removed, vec!["b1"], "positive control at 1.0 cancelVuln must hit");
        let override_scaled = select_cancel_effects_with_vuln(&list, 1, &[0.50], true, 100.0, 0.4);
        assert!(override_scaled.removed.is_empty());
        assert!((override_scaled.attempts[0].rate - 40.0).abs() < 1e-9);
    }

    #[test]
    fn negate_filters_by_slot_level_not_magic_level() {
        let effects = [
            CleanEffectEntry {
                key: "low_slot_high_ml",
                category: "POISON",
                stack_family: None,
                kind_type: "debuff",
                level: 3,
                magic_level: 90,
                dispellable: true,
                debuff: true,
            },
            CleanEffectEntry {
                key: "high_slot_low_ml",
                category: "POISON",
                stack_family: None,
                kind_type: "debuff",
                level: 4,
                magic_level: 20,
                dispellable: true,
                debuff: true,
            },
        ];
        let sel3 = select_negate_effects(&effects, &["POISON"], 3, true);
        assert_eq!(sel3.removed, vec!["low_slot_high_ml"]);
        assert_eq!(sel3.kept, vec!["high_slot_low_ml"]);
        let sel0 = select_negate_effects(&effects, &["POISON"], 0, true);
        assert_eq!(sel0.removed, vec!["low_slot_high_ml", "high_slot_low_ml"]);
        let miss = select_negate_effects(&effects, &["POISON"], 3, false);
        assert!(miss.removed.is_empty());
    }

    #[test]
    fn quiver_seeds_unlock_helpers_match_c4() {
        assert_eq!(quiver_grade_a_arrow_count(0.0), 450);
        assert_eq!(quiver_grade_a_arrow_count(0.29), 450);
        assert_eq!(quiver_grade_a_arrow_count(0.30), 900);
        assert_eq!(quiver_grade_a_arrow_count(0.79), 900);
        assert_eq!(quiver_grade_a_arrow_count(0.80), 1800);
        assert_eq!(quiver_grade_a_arrow_count(1.5), 1800);
        assert_eq!(count_elemental_seeds(["seed_of_fire", "seed_of_fire"]), 1);
        assert_eq!(count_elemental_seeds(["seed_of_fire", "seed_of_water"]), 2);
        assert_eq!(count_elemental_seeds(["seed_of_fire", "seed_of_water", "seed_of_wind"]), 3);
        assert!(unlock_door_succeeds(100.0, 99.9));
        assert!(unlock_door_succeeds(30.0, 29.9));
        assert!(!unlock_door_succeeds(30.0, 30.0));
        assert!(!unlock_door_succeeds(0.0, 0.0));
        assert!(should_consume_skill_items("unlock"));
    }

    #[test]
    fn escape_not_territory_polygons_and_requirement_gate() {
        // Inside each of the three canonical C4 escape-restricted territories.
        assert!(is_in_escape_restricted_territory(-114500, -249900, -2950));
        assert!(is_in_escape_restricted_territory(-116000, -251100, -2950));
        assert!(is_in_escape_restricted_territory(-113050, -251100, -2950));
        // Outside XY or outside inclusive Z bounds.
        assert!(!is_in_escape_restricted_territory(-114500, -249900, -3051));
        assert!(!is_in_escape_restricted_territory(-114500, -249900, -2849));
        assert!(!is_in_escape_restricted_territory(-116350, -251100, -2950));
        assert!(!is_in_escape_restricted_territory(-112700, -251100, -2950));
        assert!(!is_in_escape_restricted_territory(82698, 148638, -3473));

        // Skill membership matches the 12 canonical recall/escape skills (not NPC recall 4235).
        for sid in [1050, 1255, 2013, 2036, 2040, 2041, 2099, 2100, 2177, 2178, 2213, 2214] {
            assert!(has_escape_not_territory_cond(sid), "skill {sid}");
        }
        assert!(!has_escape_not_territory_cond(4235));
        assert!(!has_escape_not_territory_cond(1013));

        let restricted_state = SkillRequirementState {
            hp: 100.0,
            max_hp: 100.0,
            in_restricted_territory: true,
            ..SkillRequirementState::default()
        };
        let req = SkillRequirementInput {
            not_territory: true,
            ..SkillRequirementInput::default()
        };
        assert_eq!(
            evaluate_active_skill_requirements(&restricted_state, &req).map(|f| f.reason),
            Some("not_territory")
        );
        let free_state = SkillRequirementState {
            in_restricted_territory: false,
            ..restricted_state
        };
        assert_eq!(evaluate_active_skill_requirements(&free_state, &req), None);
    }

    #[test]
    fn extended_operate_cond_helpers_and_controls() {
        // can_summon_siege_golem
        assert!(is_siege_golem_summon_skill(13));
        assert!(is_siege_golem_summon_skill(299));
        assert!(!is_siege_golem_summon_skill(1128));

        // consume_body
        assert!(validate_consume_body_target(true, true, false));
        assert!(!validate_consume_body_target(true, false, false));
        assert!(!validate_consume_body_target(false, true, false));
        assert!(!validate_consume_body_target(true, true, true));

        // target_race
        assert_eq!(required_target_race(true, None), Some("undead"));
        assert_eq!(required_target_race(true, Some("beast")), Some("beast"));
        assert_eq!(required_target_race(false, None), None);
        assert!(target_race_matches("race_undead", "undead", false));
        assert!(target_race_matches("undead", "etc", true));
        assert!(target_race_matches("race_beast", "beast", false));
        assert!(!target_race_matches("race_undead", "beast", false));
        assert_eq!(player_race_name(0), "human");
        assert_eq!(player_race_name(4), "dwarf");
        assert_eq!(player_race_name(99), "");

        // op_alignment
        assert_eq!(alignment_requirement_for_skill(2213), Some(false));
        assert_eq!(alignment_requirement_for_skill(1050), None);
        assert!(alignment_satisfied(false, 0));
        assert!(!alignment_satisfied(false, 500));
        assert!(alignment_satisfied(true, 1));
        assert!(!alignment_satisfied(true, 0));

        // op_home
        assert_eq!(home_requirement_for_skill(2177), Some(HomeRequirement::ClanHall));
        assert_eq!(home_requirement_for_skill(2178), Some(HomeRequirement::Castle));
        assert_eq!(home_requirement_for_skill(1050), None);
        assert!(home_requirement_satisfied(HomeRequirement::ClanHall, false, true));
        assert!(!home_requirement_satisfied(HomeRequirement::ClanHall, true, false));
        assert!(home_requirement_satisfied(HomeRequirement::Castle, true, false));
        assert!(!home_requirement_satisfied(HomeRequirement::Castle, false, true));
        assert!(home_requirement_satisfied(HomeRequirement::Homeless, false, false));
        assert!(!home_requirement_satisfied(HomeRequirement::Homeless, false, true));

        // op_companion
        assert_eq!(companion_requirement_for_skill(2179), Some(CompanionRequirement::Pet));
        assert_eq!(companion_requirement_for_skill(1016), None);
        assert!(companion_target_matches(CompanionRequirement::Pet, true, false));
        assert!(!companion_target_matches(CompanionRequirement::Pet, false, true));
        assert!(companion_target_matches(CompanionRequirement::Summon, false, true));
        assert!(!companion_target_matches(CompanionRequirement::Summon, true, false));
        assert!(companion_target_matches(CompanionRequirement::Any, true, false));
        assert!(companion_target_matches(CompanionRequirement::Any, false, true));
        assert!(!companion_target_matches(CompanionRequirement::Any, false, false));

        // op_wyvern, check_sex, check_level, target_my_pledge, op_use_firecracker, op_siege_hammer
        assert!(requires_wyvern_mount(4289));
        assert!(!requires_wyvern_mount(327));
        assert_eq!(required_sex_for_skill(2134), Some(1));
        assert_eq!(required_sex_for_skill(2135), Some(1));
        assert_eq!(required_sex_for_skill(2129), None);
        assert_eq!(check_level_range_for_skill(2168, 1), Some((1, 19)));
        assert_eq!(check_level_range_for_skill(2168, 5), Some((61, 75)));
        assert_eq!(check_level_range_for_skill(2168, 6), Some((76, 80)));
        assert_eq!(check_level_range_for_skill(2168, 7), None);
        assert!(target_level_range_holds(19, 1, 19));
        assert!(!target_level_range_holds(20, 1, 19));
        assert!(target_my_pledge_for_skill(7005, 4));
        assert!(!target_my_pledge_for_skill(7005, 3));
        assert!(is_same_pledge(7, 7));
        assert!(!is_same_pledge(0, 0));
        assert!(!is_same_pledge(7, 8));
        assert_eq!(firecracker_clearance_for_skill(2025), Some(300));
        assert_eq!(firecracker_clearance_for_skill(1050), None);
        assert!(firecracker_clearance_ok(Some(-3000), Some(-3000)));
        assert!(!firecracker_clearance_ok(Some(-3000), Some(-2800)));
        assert!(firecracker_clearance_ok(None, None));
        assert!(requires_siege_hammer_target(325));
        assert!(!requires_siege_hammer_target(100));
        assert!(is_siege_hammer_npc_race("siege_weapon"));
        assert!(!is_siege_hammer_npc_race("beast"));

        // Integrated evaluator checks (positive and negative controls).
        let base = SkillRequirementState { hp: 100.0, max_hp: 100.0, ..SkillRequirementState::default() };
        assert_eq!(
            evaluate_active_skill_requirements(&base, &SkillRequirementInput { require_wyvern: true, ..SkillRequirementInput::default() }).map(|f| f.reason),
            Some("wyvern")
        );
        assert_eq!(
            evaluate_active_skill_requirements(&SkillRequirementState { on_wyvern: true, ..base.clone() }, &SkillRequirementInput { require_wyvern: true, ..SkillRequirementInput::default() }),
            None
        );
        assert_eq!(
            evaluate_active_skill_requirements(&base, &SkillRequirementInput { required_sex: Some(1), ..SkillRequirementInput::default() }).map(|f| f.reason),
            Some("sex")
        );
        assert_eq!(
            evaluate_active_skill_requirements(&SkillRequirementState { actor_sex: 1, ..base.clone() }, &SkillRequirementInput { required_sex: Some(1), ..SkillRequirementInput::default() }),
            None
        );
        assert_eq!(
            evaluate_active_skill_requirements(&SkillRequirementState { actor_karma: 100, ..base.clone() }, &SkillRequirementInput { alignment_chaotic: Some(false), ..SkillRequirementInput::default() }).map(|f| f.reason),
            Some("alignment")
        );
        assert_eq!(
            evaluate_active_skill_requirements(&base, &SkillRequirementInput { alignment_chaotic: Some(false), ..SkillRequirementInput::default() }),
            None
        );
        assert_eq!(
            evaluate_active_skill_requirements(&base, &SkillRequirementInput { home: Some(HomeRequirement::ClanHall), ..SkillRequirementInput::default() }).map(|f| f.reason),
            Some("home")
        );
        assert_eq!(
            evaluate_active_skill_requirements(&SkillRequirementState { has_clan_hall: true, ..base.clone() }, &SkillRequirementInput { home: Some(HomeRequirement::ClanHall), ..SkillRequirementInput::default() }),
            None
        );
        assert_eq!(
            evaluate_active_skill_requirements(&base, &SkillRequirementInput { level_range: Some((1, 19)), ..SkillRequirementInput::default() }).map(|f| f.reason),
            Some("level_range")
        );
        assert_eq!(
            evaluate_active_skill_requirements(&SkillRequirementState { target_level: 15, ..base.clone() }, &SkillRequirementInput { level_range: Some((1, 19)), ..SkillRequirementInput::default() }),
            None
        );
        assert_eq!(
            evaluate_active_skill_requirements(&base, &SkillRequirementInput { target_my_pledge: true, ..SkillRequirementInput::default() }).map(|f| f.reason),
            Some("target_my_pledge")
        );
        assert_eq!(
            evaluate_active_skill_requirements(&SkillRequirementState { actor_clan_id: 42, target_clan_id: 42, ..base.clone() }, &SkillRequirementInput { target_my_pledge: true, ..SkillRequirementInput::default() }),
            None
        );
        assert_eq!(
            evaluate_active_skill_requirements(&base, &SkillRequirementInput { firecracker_clearance: true, ..SkillRequirementInput::default() }).map(|f| f.reason),
            Some("firecracker")
        );
        assert_eq!(
            evaluate_active_skill_requirements(&SkillRequirementState { firecracker_open_sky: true, ..base }, &SkillRequirementInput { firecracker_clearance: true, ..SkillRequirementInput::default() }),
            None
        );
    }
}
