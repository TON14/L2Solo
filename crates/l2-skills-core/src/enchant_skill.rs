#![forbid(unsafe_code)]
//! Chronicle 4 skill enchanting domain rules (protocol `0xd0:0x06/0x07`, `0xfe:0x17/0x18`).
//!
//! Covers Lv76+ 3rd-class skill enchanting across Power (`101..=130`) and Cost (`141..=170`)
//! routes, SP/EXP/Secret Book of Giants (`6622`) requirements, EXP-floor preservation so
//! enchanting cannot de-level below Lv76, level-scaled C4 success rates, and enchanted
//! power/MP scaling overrides.

/// Secret Book of Giants item template id (`data/Items/Others/c4_castle_services.json`).
pub const SECRET_BOOK_OF_GIANTS_ID: u32 = 6622;
/// Minimum character level required for Chronicle 4 skill enchanting.
pub const SKILL_ENCHANT_MIN_LEVEL: i32 = 76;
/// Minimum 3rd-class transfer id in Chronicle 4 (`88..=118`).
pub const SKILL_ENCHANT_MIN_CLASS_ID: i32 = 88;
/// Base skill level for route 1 (Power, `+1..=+30` -> `101..=130`).
pub const ENCHANT_ROUTE_POWER_BASE: i32 = 101;
/// Base skill level for route 2 (Cost, `+1..=+30` -> `141..=170`).
pub const ENCHANT_ROUTE_COST_BASE: i32 = 141;
/// Maximum enchant tier per route in Chronicle 4 (`+30`).
pub const ENCHANT_MAX_TIER: i32 = 30;
/// Item requirement category sent in `ExEnchantSkillInfo` (`0xfe:0x18`).
pub const ENCHANT_REQ_ITEM_TYPE: i32 = 4;

/// Enchant route for a Chronicle 4 skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnchantRoute {
    /// Route 1 (`101..=130`): increases skill power/potency (`+2%` per tier).
    Power,
    /// Route 2 (`141..=170`): reduces skill MP cost (`-1%` per tier, floored at 1 MP).
    Cost,
}

impl EnchantRoute {
    #[inline]
    pub const fn base_level(self) -> i32 {
        match self {
            Self::Power => ENCHANT_ROUTE_POWER_BASE,
            Self::Cost => ENCHANT_ROUTE_COST_BASE,
        }
    }

    #[inline]
    pub const fn from_skill_level(level: i32) -> Option<(Self, i32)> {
        if level >= ENCHANT_ROUTE_POWER_BASE
            && level < ENCHANT_ROUTE_POWER_BASE + ENCHANT_MAX_TIER
        {
            Some((Self::Power, level - ENCHANT_ROUTE_POWER_BASE + 1))
        } else if level >= ENCHANT_ROUTE_COST_BASE
            && level < ENCHANT_ROUTE_COST_BASE + ENCHANT_MAX_TIER
        {
            Some((Self::Cost, level - ENCHANT_ROUTE_COST_BASE + 1))
        } else {
            None
        }
    }
}

/// Static enchantable skill descriptor matching maxed Chronicle 4 base levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnchantSkillSpec {
    pub skill_id: i32,
    pub base_level: i32,
    pub route: EnchantRoute,
    pub name: &'static str,
}

/// Concrete resolved enchant step (`target_level` from `prereq_level`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnchantSkillStep {
    pub skill_id: i32,
    pub base_level: i32,
    pub prereq_level: i32,
    pub target_level: i32,
    pub tier: i32,
    pub route: EnchantRoute,
    pub sp_cost: i32,
    pub exp_cost: i64,
    pub book_required: bool,
    pub rate_pct: i32,
}

/// Reason a skill enchant info/attempt request is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnchantRejectReason {
    LevelTooLow,
    NotThirdClass,
    UnknownStep,
    SkillNotAtPrerequisite,
    InsufficientSp,
    InsufficientExp,
    MissingBook,
}

impl EnchantRejectReason {
    pub const fn message(self) -> &'static str {
        match self {
            Self::LevelTooLow => "Skill enchanting requires character level 76 or higher.",
            Self::NotThirdClass => "Skill enchanting requires a completed 3rd class transfer.",
            Self::UnknownStep => "That skill cannot be enchanted to the requested level.",
            Self::SkillNotAtPrerequisite => "You do not meet the required skill level to enchant.",
            Self::InsufficientSp => "You do not have enough SP to enchant this skill.",
            Self::InsufficientExp => "You do not have enough EXP above level 76 to enchant this skill.",
            Self::MissingBook => "You need a Secret Book of Giants to enchant this skill.",
        }
    }
}

/// Catalog of Chronicle 4 enchantable skills across Fighter/Archer/Dagger/Mage/Healer/Buffer trees.
/// Every `base_level` matches the verified max base level in `data/Skills/Active/active.json`.
pub const ENCHANTABLE_SKILLS: &[EnchantSkillSpec] = &[
    EnchantSkillSpec { skill_id: 1, base_level: 37, route: EnchantRoute::Power, name: "Triple Slash" },
    EnchantSkillSpec { skill_id: 1, base_level: 37, route: EnchantRoute::Cost, name: "Triple Slash" },
    EnchantSkillSpec { skill_id: 3, base_level: 24, route: EnchantRoute::Power, name: "Power Strike" },
    EnchantSkillSpec { skill_id: 5, base_level: 31, route: EnchantRoute::Power, name: "Double Sonic Slash" },
    EnchantSkillSpec { skill_id: 5, base_level: 31, route: EnchantRoute::Cost, name: "Double Sonic Slash" },
    EnchantSkillSpec { skill_id: 6, base_level: 37, route: EnchantRoute::Power, name: "Sonic Blaster" },
    EnchantSkillSpec { skill_id: 6, base_level: 37, route: EnchantRoute::Cost, name: "Sonic Blaster" },
    EnchantSkillSpec { skill_id: 16, base_level: 24, route: EnchantRoute::Power, name: "Mortal Blow" },
    EnchantSkillSpec { skill_id: 19, base_level: 37, route: EnchantRoute::Power, name: "Double Shot" },
    EnchantSkillSpec { skill_id: 19, base_level: 37, route: EnchantRoute::Cost, name: "Double Shot" },
    EnchantSkillSpec { skill_id: 28, base_level: 49, route: EnchantRoute::Cost, name: "Aggression" },
    EnchantSkillSpec { skill_id: 30, base_level: 37, route: EnchantRoute::Power, name: "Backstab" },
    EnchantSkillSpec { skill_id: 30, base_level: 37, route: EnchantRoute::Cost, name: "Backstab" },
    EnchantSkillSpec { skill_id: 56, base_level: 24, route: EnchantRoute::Power, name: "Power Shot" },
    EnchantSkillSpec { skill_id: 100, base_level: 15, route: EnchantRoute::Cost, name: "Stun Attack" },
    EnchantSkillSpec { skill_id: 101, base_level: 24, route: EnchantRoute::Cost, name: "Stun Shot" },
    EnchantSkillSpec { skill_id: 263, base_level: 21, route: EnchantRoute::Power, name: "Deadly Blow" },
    EnchantSkillSpec { skill_id: 263, base_level: 21, route: EnchantRoute::Cost, name: "Deadly Blow" },
    EnchantSkillSpec { skill_id: 1011, base_level: 18, route: EnchantRoute::Power, name: "Heal" },
    EnchantSkillSpec { skill_id: 1015, base_level: 15, route: EnchantRoute::Cost, name: "Battle Heal" },
    EnchantSkillSpec { skill_id: 1027, base_level: 15, route: EnchantRoute::Cost, name: "Group Heal" },
    EnchantSkillSpec { skill_id: 1040, base_level: 3, route: EnchantRoute::Cost, name: "Shield" },
    EnchantSkillSpec { skill_id: 1068, base_level: 3, route: EnchantRoute::Cost, name: "Might" },
    EnchantSkillSpec { skill_id: 1077, base_level: 3, route: EnchantRoute::Cost, name: "Focus" },
    EnchantSkillSpec { skill_id: 1085, base_level: 3, route: EnchantRoute::Cost, name: "Acumen" },
    EnchantSkillSpec { skill_id: 1177, base_level: 5, route: EnchantRoute::Power, name: "Wind Strike" },
    EnchantSkillSpec { skill_id: 1204, base_level: 2, route: EnchantRoute::Cost, name: "Wind Walk" },
    EnchantSkillSpec { skill_id: 1230, base_level: 28, route: EnchantRoute::Power, name: "Prominence" },
    EnchantSkillSpec { skill_id: 1230, base_level: 28, route: EnchantRoute::Cost, name: "Prominence" },
    EnchantSkillSpec { skill_id: 1235, base_level: 28, route: EnchantRoute::Power, name: "Hydro Blast" },
    EnchantSkillSpec { skill_id: 1235, base_level: 28, route: EnchantRoute::Cost, name: "Hydro Blast" },
    EnchantSkillSpec { skill_id: 1239, base_level: 28, route: EnchantRoute::Power, name: "Hurricane" },
    EnchantSkillSpec { skill_id: 1239, base_level: 28, route: EnchantRoute::Cost, name: "Hurricane" },
];

/// Returns `true` when `class_id` represents a completed Chronicle 4 3rd class transfer.
#[inline]
pub const fn is_third_class(class_id: i32) -> bool {
    class_id >= SKILL_ENCHANT_MIN_CLASS_ID && class_id <= 118
}

/// Chronicle 4 success chance percentage for a 1-based enchant tier (`1..=30`) and player level.
///
/// Tier 1..=3 matches the Chronicle 4 baseline: Lv76 = 82%, Lv77 = 92%, Lv78+ = 97%.
#[inline]
pub const fn enchant_success_rate(tier: i32, player_level: i32) -> i32 {
    let base_76 = match tier {
        1..=3 => 82,
        4..=6 => 43,
        7..=9 => 21,
        10..=12 => 10,
        _ => 5,
    };
    let lvl_bonus = if player_level >= 78 {
        15
    } else if player_level == 77 {
        10
    } else {
        0
    };
    let rate = base_76 + lvl_bonus;
    if rate > 97 { 97 } else if rate < 1 { 1 } else { rate }
}

/// Chronicle 4 `(sp_cost, exp_cost)` curve for a 1-based enchant tier (`1..=30`).
#[inline]
pub const fn enchant_sp_exp_cost(tier: i32) -> (i32, i64) {
    let t = if tier < 1 { 1 } else if tier > ENCHANT_MAX_TIER { ENCHANT_MAX_TIER } else { tier };
    let sp = 100_000 + (t - 1) * 50_000;
    let exp = 2_000_000i64 + ((t - 1) as i64) * 500_000i64;
    (sp, exp)
}

/// Resolves an enchant step from `(skill_id, target_level)` for `player_level`.
pub fn enchant_step_for_target(
    skill_id: i32,
    target_level: i32,
    player_level: i32,
) -> Option<EnchantSkillStep> {
    let (route, tier) = EnchantRoute::from_skill_level(target_level)?;
    let spec = ENCHANTABLE_SKILLS
        .iter()
        .find(|s| s.skill_id == skill_id && s.route == route)?;
    let prereq_level = if tier == 1 {
        spec.base_level
    } else {
        target_level - 1
    };
    let (sp_cost, exp_cost) = enchant_sp_exp_cost(tier);
    Some(EnchantSkillStep {
        skill_id,
        base_level: spec.base_level,
        prereq_level,
        target_level,
        tier,
        route,
        sp_cost,
        exp_cost,
        book_required: tier == 1,
        rate_pct: enchant_success_rate(tier, player_level),
    })
}

/// Lists all immediately available enchant steps for a character's owned `(skill_id, level)` pairs.
pub fn eligible_enchant_steps(
    known_skills: &[(i32, i32)],
    player_level: i32,
) -> Vec<EnchantSkillStep> {
    if player_level < SKILL_ENCHANT_MIN_LEVEL {
        return Vec::new();
    }
    let mut out = Vec::new();
    for &(skill_id, current_level) in known_skills {
        for spec in ENCHANTABLE_SKILLS {
            if spec.skill_id != skill_id {
                continue;
            }
            if current_level == spec.base_level {
                if let Some(step) =
                    enchant_step_for_target(skill_id, spec.route.base_level(), player_level)
                {
                    out.push(step);
                }
            } else if let Some((route, tier)) = EnchantRoute::from_skill_level(current_level)
                && route == spec.route
                && tier < ENCHANT_MAX_TIER
                && let Some(step) = enchant_step_for_target(skill_id, current_level + 1, player_level)
            {
                out.push(step);
            }
        }
    }
    out.sort_by_key(|s| (s.skill_id, s.target_level));
    out
}

/// Validates a `RequestExEnchantSkill` (`0xd0:0x07`) attempt without mutating state.
#[allow(clippy::too_many_arguments)]
pub fn validate_enchant_attempt(
    player_level: i32,
    class_id: i32,
    player_sp: i64,
    player_exp: i64,
    min_exp_for_76: i64,
    owned_skill_level: Option<i32>,
    book_count: i64,
    skill_id: i32,
    target_level: i32,
) -> Result<EnchantSkillStep, EnchantRejectReason> {
    if player_level < SKILL_ENCHANT_MIN_LEVEL {
        return Err(EnchantRejectReason::LevelTooLow);
    }
    if !is_third_class(class_id) {
        return Err(EnchantRejectReason::NotThirdClass);
    }
    let step = enchant_step_for_target(skill_id, target_level, player_level)
        .ok_or(EnchantRejectReason::UnknownStep)?;
    if owned_skill_level != Some(step.prereq_level) {
        return Err(EnchantRejectReason::SkillNotAtPrerequisite);
    }
    if player_sp < i64::from(step.sp_cost) {
        return Err(EnchantRejectReason::InsufficientSp);
    }
    if player_exp < min_exp_for_76.saturating_add(step.exp_cost) {
        return Err(EnchantRejectReason::InsufficientExp);
    }
    if step.book_required && book_count < 1 {
        return Err(EnchantRejectReason::MissingBook);
    }
    Ok(step)
}

/// Scales `(base_power, base_mp)` for an enchanted skill level (`101..=130` or `141..=170`).
/// Non-enchanted skill levels are returned unchanged.
#[inline]
pub fn enchant_power_mp_override(level: i32, base_power: f64, base_mp: f64) -> (f64, f64) {
    match EnchantRoute::from_skill_level(level) {
        Some((EnchantRoute::Power, tier)) => {
            let mul = 1.0 + 0.02 * f64::from(tier);
            (base_power * mul, base_mp)
        }
        Some((EnchantRoute::Cost, tier)) => {
            let mul = (1.0 - 0.01 * f64::from(tier)).max(0.5);
            let mp = if base_mp > 0.0 {
                (base_mp * mul).max(1.0)
            } else {
                0.0
            };
            (base_power, mp)
        }
        None => (base_power, base_mp),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_rates_and_costs_follow_c4_bounds() {
        assert_eq!(enchant_success_rate(1, 76), 82);
        assert_eq!(enchant_success_rate(1, 77), 92);
        assert_eq!(enchant_success_rate(1, 78), 97);
        assert_eq!(enchant_success_rate(10, 76), 10);
        assert_eq!(enchant_sp_exp_cost(1), (100_000, 2_000_000));
        assert_eq!(enchant_sp_exp_cost(2), (150_000, 2_500_000));
        assert_eq!(EnchantRoute::from_skill_level(37), None);
        assert_eq!(EnchantRoute::from_skill_level(101), Some((EnchantRoute::Power, 1)));
        assert_eq!(EnchantRoute::from_skill_level(130), Some((EnchantRoute::Power, 30)));
        assert_eq!(EnchantRoute::from_skill_level(131), None);
        assert_eq!(EnchantRoute::from_skill_level(141), Some((EnchantRoute::Cost, 1)));
        assert_eq!(EnchantRoute::from_skill_level(170), Some((EnchantRoute::Cost, 30)));
        assert_eq!(EnchantRoute::from_skill_level(171), None);
    }

    #[test]
    fn validate_enchant_attempt_rejects_and_accepts_accurately() {
        let min76 = 931_275_828i64;
        let ok_exp = min76 + 5_000_000;
        let ok = validate_enchant_attempt(78, 88, 500_000, ok_exp, min76, Some(37), 1, 1, 101)
            .expect("valid +1 Power Triple Slash");
        assert_eq!(ok.tier, 1);
        assert_eq!(ok.rate_pct, 97);
        assert!(ok.book_required);
        assert_eq!(ok.prereq_level, 37);

        // Negative controls
        assert_eq!(
            validate_enchant_attempt(75, 88, 500_000, ok_exp, min76, Some(37), 1, 1, 101),
            Err(EnchantRejectReason::LevelTooLow)
        );
        assert_eq!(
            validate_enchant_attempt(78, 2, 500_000, ok_exp, min76, Some(37), 1, 1, 101),
            Err(EnchantRejectReason::NotThirdClass)
        );
        assert_eq!(
            validate_enchant_attempt(78, 88, 99_999, ok_exp, min76, Some(37), 1, 1, 101),
            Err(EnchantRejectReason::InsufficientSp)
        );
        assert_eq!(
            validate_enchant_attempt(78, 88, 500_000, min76 + 1_999_999, min76, Some(37), 1, 1, 101),
            Err(EnchantRejectReason::InsufficientExp)
        );
        assert_eq!(
            validate_enchant_attempt(78, 88, 500_000, ok_exp, min76, Some(37), 0, 1, 101),
            Err(EnchantRejectReason::MissingBook)
        );
        assert_eq!(
            validate_enchant_attempt(78, 88, 500_000, ok_exp, min76, Some(101), 1, 1, 101),
            Err(EnchantRejectReason::SkillNotAtPrerequisite)
        );
        // Step +2 (102) does not require a Secret Book of Giants.
        let step2 = validate_enchant_attempt(78, 88, 500_000, ok_exp, min76, Some(101), 0, 1, 102)
            .expect("+2 should not require book");
        assert!(!step2.book_required);
        assert_eq!(step2.sp_cost, 150_000);
    }

    #[test]
    fn enchant_power_mp_override_scales_routes() {
        assert_eq!(enchant_power_mp_override(37, 100.0, 50.0), (100.0, 50.0));
        let (p1, m1) = enchant_power_mp_override(101, 100.0, 50.0);
        assert!((p1 - 102.0).abs() < 1e-9);
        assert!((m1 - 50.0).abs() < 1e-9);
        let (p2, m2) = enchant_power_mp_override(145, 100.0, 50.0);
        assert!((p2 - 100.0).abs() < 1e-9);
        assert!((m2 - 47.5).abs() < 1e-9);
    }

    #[test]
    fn eligible_list_returns_both_routes_for_maxed_skill() {
        let list = eligible_enchant_steps(&[(1, 37), (3, 9)], 78);
        let targets: Vec<(i32, i32)> = list.iter().map(|s| (s.skill_id, s.target_level)).collect();
        assert_eq!(targets, vec![(1, 101), (1, 141)]);
        assert!(eligible_enchant_steps(&[(1, 37)], 75).is_empty());
    }
}
