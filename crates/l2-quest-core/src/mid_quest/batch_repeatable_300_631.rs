//! Pure-safe Rust table-driven repeatable hunting quests:
//! `Q300`, `Q431`, `Q432`, `Q629`, `Q631`.
//!
//! Reference: public Chronicle 4 quest catalogs (https://l2hub.info/c4/quests).

use std::collections::BTreeMap;

use crate::declarative::QuestStatus;
use crate::mid_quest::{
    link, page, rng_int, MidEventNpcs, MidQuestContext, MidQuestMeta, MidQuestOutcome, MidStepSpec,
    ADENA_ITEM_ID, SOUND_ACCEPT, SOUND_FINISH, SOUND_ITEMGET, SOUND_MIDDLE,
};

pub const IDS: &[i32] = &[300, 431, 432, 629, 631];

const Q300_MOBS: &[i32] = &[577, 578, 579, 580, 582];
const Q431_MOBS: &[i32] = &[786, 787];
const Q432_MOBS: &[i32] = &[1103];
const Q629_MOBS: &[i32] = &[1508, 1509, 1510, 1511, 1512, 1513, 1514, 1515, 1516, 1517];
const Q631_MOBS: &[i32] = &[
    1460, 1461, 1462, 1463, 1464, 1465, 1466, 1467, 1479, 1480, 1481, 1482, 1483, 1484, 1485, 1486,
    1498, 1499, 1500, 1501, 1502, 1503, 1504, 1505,
];

#[derive(Clone, Copy)]
enum TurnInReward {
    Fixed(&'static [(i32, i64)]),
    /// Random equal-weight pick among `(item_id, qty, is_adena)`.
    Random(&'static [(i32, i64, bool)]),
    /// Player selects by event key `pick_<key>`.
    Choice(&'static [(&'static str, &'static str, i32, i64)]),
}

#[derive(Clone, Copy)]
struct HuntQuestSpec {
    id: i32,
    name: &'static str,
    npc_name: &'static str,
    npc: i32,
    npcs: &'static [i32],
    min_level: i32,
    drop_item: i32,
    drop_name: &'static str,
    cap: i64,
    drop_chance_pct: i32,
    mobs: &'static [i32],
    quest_items: &'static [i32],
    reward: TurnInReward,
}

const Q300_RANDOM_REWARDS: &[(i32, i64, bool)] = &[
    (ADENA_ITEM_ID, 30_000, true),
    (1867, 50, false),
    (1872, 50, false),
];

const Q631_CHOICES: &[(&str, &str, i32, i64)] = &[
    ("mold_glue", "15 Mold Glue", 4039, 15),
    ("asofe", "15 Asofe", 4043, 15),
    ("thons", "15 Thons", 4044, 15),
    ("mold_lubricant", "10 Mold Lubricant", 4040, 10),
    ("enria", "10 Enria", 4042, 10),
    ("mold_hardener", "5 Mold Hardener", 4041, 5),
];

const SPECS: &[HuntQuestSpec] = &[
    HuntQuestSpec {
        id: 300,
        name: "Hunting Leto Lizardman",
        npc_name: "Guard Rath",
        npc: 7126,
        npcs: &[7126],
        min_level: 34,
        drop_item: 7139,
        drop_name: "Bracelet of Lizardman",
        cap: 60,
        drop_chance_pct: 50,
        mobs: Q300_MOBS,
        quest_items: &[7139],
        reward: TurnInReward::Random(Q300_RANDOM_REWARDS),
    },
    HuntQuestSpec {
        id: 431,
        name: "Wedding March",
        npc_name: "Melody Maestro Kantabilon",
        npc: 8042,
        npcs: &[8042],
        min_level: 38,
        drop_item: 7540,
        drop_name: "Silver Crystal",
        cap: 50,
        drop_chance_pct: 50,
        mobs: Q431_MOBS,
        quest_items: &[7540],
        reward: TurnInReward::Fixed(&[(7062, 25)]),
    },
    HuntQuestSpec {
        id: 432,
        name: "Birthday Party Song",
        npc_name: "Melody Maestro Octavia",
        npc: 8043,
        npcs: &[8043],
        min_level: 31,
        drop_item: 7541,
        drop_name: "Red Crystal",
        cap: 50,
        drop_chance_pct: 100,
        mobs: Q432_MOBS,
        quest_items: &[7541],
        reward: TurnInReward::Fixed(&[(7061, 25)]),
    },
    HuntQuestSpec {
        id: 629,
        name: "Clean Up the Swamp of Screams",
        npc_name: "Mercenary Captain Pierce",
        npc: 8553,
        npcs: &[8553],
        min_level: 66,
        drop_item: 7250,
        drop_name: "Talon of Stakato",
        cap: 100,
        drop_chance_pct: 60,
        mobs: Q629_MOBS,
        quest_items: &[7250],
        reward: TurnInReward::Fixed(&[(7251, 20)]),
    },
    HuntQuestSpec {
        id: 631,
        name: "Delicious Top Choice Meat",
        npc_name: "Beast Herder Tunatun",
        npc: 8537,
        npcs: &[8537],
        min_level: 65,
        drop_item: 7546,
        drop_name: "Top Quality Meat",
        cap: 120,
        drop_chance_pct: 80,
        mobs: Q631_MOBS,
        quest_items: &[7546],
        reward: TurnInReward::Choice(Q631_CHOICES),
    },
];

fn spec_for(id: i32) -> Option<&'static HuntQuestSpec> {
    SPECS.iter().find(|s| s.id == id)
}

fn step_spec(
    takes: Vec<(i32, i64)>,
    gives: Vec<(i32, i64)>,
    status: QuestStatus,
    variables: BTreeMap<String, String>,
) -> MidStepSpec {
    MidStepSpec {
        takes,
        gives,
        exp: 0,
        sp: 0,
        status,
        variables,
        preserve_live_vars: false,
        pk: None,
        promote_class_to: None,
        grant_noblesse: false,
    }
}

fn with_cond(cond: i32) -> BTreeMap<String, String> {
    let mut vars = BTreeMap::new();
    vars.insert("cond".to_owned(), cond.to_string());
    vars
}

pub fn meta(id: i32) -> Option<MidQuestMeta> {
    let s = spec_for(id)?;
    Some(MidQuestMeta {
        id: s.id,
        name: s.name,
        npcs: s.npcs,
        start_npcs: s.npcs,
        kill_npcs: s.mobs,
        quest_items: s.quest_items,
        quest_spawns: &[],
        has_on_kill: true,
        has_on_abort: true,
        needs_adena_rate: matches!(s.reward, TurnInReward::Random(_)),
        needs_nearby_talk_npc: false,
        needs_active_npc_talk: true,
        needs_owned_spawns: false,
        needs_pk_and_sin_eater: false,
        needs_active_quest_count: false,
    })
}

pub fn event_npcs(id: i32, event: &str) -> MidEventNpcs {
    let Some(s) = spec_for(id) else {
        return MidEventNpcs::None;
    };
    if matches!(event, "start" | "reward" | "quit") || event.starts_with("pick_") {
        MidEventNpcs::One(s.npc)
    } else {
        MidEventNpcs::None
    }
}

pub fn can_talk(id: i32, ctx: &MidQuestContext) -> bool {
    let Some(s) = spec_for(id) else {
        return false;
    };
    ctx.is_started() || ctx.level >= s.min_level
}

pub fn on_talk(id: i32, ctx: &MidQuestContext, npc_id: i32) -> MidQuestOutcome {
    let Some(s) = spec_for(id) else {
        return MidQuestOutcome::none();
    };
    if npc_id != s.npc {
        return MidQuestOutcome::none();
    }
    if !ctx.is_started() {
        if ctx.level < s.min_level {
            return MidQuestOutcome::html_only(page(
                s.npc_name,
                &format!("Return once you reach level {} to accept {}.", s.min_level, s.name),
                "",
            ));
        }
        return MidQuestOutcome::html_only(page(
            s.npc_name,
            &format!("Collect {}x {} for a reward.", s.cap, s.drop_name),
            &link(s.id, "start", &format!("Accept {}", s.name)),
        ));
    }
    let have = ctx.count(s.drop_item);
    if have >= s.cap {
        let actions = match s.reward {
            TurnInReward::Fixed(_) | TurnInReward::Random(_) => {
                format!(
                    "{}<br>{}",
                    link(s.id, "reward", "Claim reward"),
                    link(s.id, "quit", "Quit quest"),
                )
            }
            TurnInReward::Choice(choices) => {
                let mut html = String::new();
                for &(key, label, _, _) in choices {
                    html.push_str(&link(s.id, &format!("pick_{key}"), label));
                    html.push_str("<br>");
                }
                html.push_str(&link(s.id, "quit", "Quit quest"));
                html
            }
        };
        return MidQuestOutcome::html_only(page(
            s.npc_name,
            &format!("You have gathered {}/{}.", have, s.cap),
            &actions,
        ));
    }
    MidQuestOutcome::html_only(page(
        s.npc_name,
        &format!("{}: {}/{}.", s.drop_name, have, s.cap),
        &link(s.id, "quit", "Quit quest"),
    ))
}

pub fn on_event(
    id: i32,
    ctx: &MidQuestContext,
    event: &str,
    rng: &mut impl FnMut() -> f64,
) -> MidQuestOutcome {
    let Some(s) = spec_for(id) else {
        return MidQuestOutcome::none();
    };
    if ctx.active_npc_talk_id != s.npc {
        return MidQuestOutcome::none();
    }
    if event == "start" && !ctx.is_started() && ctx.level >= s.min_level {
        let mut out = MidQuestOutcome::none();
        out.apply_step(step_spec(Vec::new(), Vec::new(), QuestStatus::Started, with_cond(1)))
            .sound(SOUND_ACCEPT);
        return out.with_html(page(
            s.npc_name,
            &format!("Bring me {}x {}.", s.cap, s.drop_name),
            "",
        ));
    }
    if event == "quit" && ctx.is_started() {
        let c = ctx.count(s.drop_item);
        let takes = if c > 0 {
            vec![(s.drop_item, c)]
        } else {
            Vec::new()
        };
        let mut out = MidQuestOutcome::none();
        out.apply_step(step_spec(takes, Vec::new(), QuestStatus::Created, BTreeMap::new()))
            .sound(SOUND_FINISH);
        return out.with_html(page(s.npc_name, "Come back if you change your mind.", ""));
    }
    if !ctx.is_started() || ctx.count(s.drop_item) < s.cap {
        return MidQuestOutcome::none();
    }
    if event == "reward" {
        let gives: Vec<(i32, i64)> = match s.reward {
            TurnInReward::Fixed(items) => items.to_vec(),
            TurnInReward::Random(pool) => {
                let idx = rng_int(pool.len() as i32, rng()) as usize;
                let (item_id, qty, is_adena) = pool[idx];
                vec![(item_id, if is_adena { ctx.scaled_adena(qty) } else { qty })]
            }
            TurnInReward::Choice(_) => return MidQuestOutcome::none(),
        };
        let mut out = MidQuestOutcome::none();
        out.apply_step(step_spec(
            vec![(s.drop_item, s.cap)],
            gives,
            QuestStatus::Created,
            BTreeMap::new(),
        ))
        .sound(SOUND_FINISH);
        return out.with_html(page(s.npc_name, "Well done. Take your reward.", ""));
    }
    if let Some(key) = event.strip_prefix("pick_")
        && let TurnInReward::Choice(choices) = s.reward
        && let Some(&(_, _, item_id, qty)) = choices.iter().find(|&&(k, _, _, _)| k == key)
    {
        let mut out = MidQuestOutcome::none();
        out.apply_step(step_spec(
            vec![(s.drop_item, s.cap)],
            vec![(item_id, qty)],
            QuestStatus::Created,
            BTreeMap::new(),
        ))
        .sound(SOUND_FINISH);
        return out.with_html(page(s.npc_name, "Thank you for the fine delivery.", ""));
    }
    MidQuestOutcome::none()
}

pub fn on_kill(
    id: i32,
    ctx: &MidQuestContext,
    npc_id: i32,
    rng: &mut impl FnMut() -> f64,
) -> MidQuestOutcome {
    let Some(s) = spec_for(id) else {
        return MidQuestOutcome::none();
    };
    if !ctx.is_started() || ctx.cond() != 1 || !s.mobs.contains(&npc_id) {
        return MidQuestOutcome::none();
    }
    let have = ctx.count(s.drop_item);
    if have >= s.cap {
        return MidQuestOutcome::none();
    }
    if s.drop_chance_pct < 100 && rng_int(100, rng()) >= s.drop_chance_pct {
        return MidQuestOutcome::none();
    }
    let reached = have.saturating_add(1) >= s.cap;
    let vars = if reached {
        with_cond(2)
    } else {
        ctx.variables.clone()
    };
    let mut out = MidQuestOutcome::none();
    out.apply_step(step_spec(
        Vec::new(),
        vec![(s.drop_item, 1)],
        QuestStatus::Started,
        vars,
    ))
    .sound(if reached { SOUND_MIDDLE } else { SOUND_ITEMGET });
    out
}

pub fn on_abort(id: i32, _ctx: &MidQuestContext) -> MidQuestOutcome {
    let Some(s) = spec_for(id) else {
        return MidQuestOutcome::none();
    };
    let mut out = MidQuestOutcome::none();
    out.abandon(s.quest_items);
    out
}
