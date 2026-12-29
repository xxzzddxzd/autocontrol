//! yslzm's daily checklist.
//!
//! Port of `autocontrol/projects/yslzm/catalog.py`. The sections follow the order of a round:
//! cardbook, auto, craft, wardrobe, activities.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::vocabulary::{
    ALIASES, COUNT_KEYS, PHASES, REASONS, REQUEST_PROBLEMS, SHORT_REASONS, STATUS_GROUPS, STEPS,
    UNITS,
};
use crate::board::catalog::{
    Catalog, CatalogConfig, Counts, Demand, Section, Status, TaskKind, TaskSpec,
};

use crate::schedule::{Schedule, ScheduleSpec};

fn section(key: &str, title: &str, aggregate: Option<&str>) -> Section {
    Section {
        key: key.to_owned(),
        title: title.to_owned(),
        aggregate: aggregate.map(str::to_owned),
    }
}

/// A daily target. All of them are in the plan from the start.
fn goal(section: &str, key: &str, title: &str) -> TaskSpec {
    TaskSpec {
        section: section.to_owned(),
        seed: true,
        ..TaskSpec::new(key, title)
    }
}

/// The same with progress, read from the first pair of counts that is there.
fn counted(goal: TaskSpec, progress: &[(&str, &str)], unit: &str) -> TaskSpec {
    TaskSpec {
        progress: progress
            .iter()
            .map(|(current, total)| ((*current).to_owned(), (*total).to_owned()))
            .collect(),
        unit: Some(unit.to_owned()),
        ..goal
    }
}

/// A concrete piece of a phase.
fn job(section: &str, key: &str, title: &str) -> TaskSpec {
    TaskSpec {
        section: section.to_owned(),
        kind: TaskKind::Job,
        ..TaskSpec::new(key, title)
    }
}

/// A limited-time activity: closed is hidden, and one that closes undone shows as missed.
fn window(key: &str, title: &str) -> TaskSpec {
    TaskSpec {
        demand: Some(Demand::Window),
        ..job("activities", key, title)
    }
}

fn goals() -> Vec<TaskSpec> {
    let cardbook = [
        ("total", "target"),
        ("ordinary_sent", "ordinary_limit"),
        ("confirmed_total", "ordinary_limit"),
    ];
    vec![
        TaskSpec {
            next_run_count: Some("next_completion".to_owned()),
            ..counted(goal("cardbook", "cardbook", "事件簿"), &cardbook, "派遣")
        },
        counted(
            goal("auto", "arena", "竞技场"),
            &[("obtained", "limit")],
            "次",
        ),
        goal("auto", "guild", "协会"),
        counted(
            goal("auto", "daily_activity", "活跃宝箱"),
            &[("chests_claimed", "chests_target")],
            "宝箱",
        ),
        goal("auto", "requested_shop", "指定商店"),
        goal("auto", "red_dots", "红点奖励"),
        goal("auto", "member_rewards", "会员奖励"),
        counted(
            goal("auto", "vigor_exchange", "元气兑换"),
            &[("used", "target")],
            "次",
        ),
        goal("auto", "pets", "宠物"),
        goal("auto", "endorsement", "代言"),
        goal("auto", "first_clears", "新关卡首通"),
        goal("auto", "free_lottery", "免费抽取"),
        goal("wardrobe", "wardrobe_palettes", "衣橱色盘"),
        goal("activities", "activities", "活动"),
    ]
}

fn jobs() -> Vec<TaskSpec> {
    // Craft has no goal of its own, so its jobs are in the plan from the start. The jobs of the
    // wardrobe and of the activities take the place of their goal once the phase reports them.
    let craft = |key, title| TaskSpec {
        seed: true,
        ..job("craft", key, title)
    };
    vec![
        craft("gold_purchase", "金币购买"),
        craft("stamina_purchase", "体力购买"),
        craft("heart_crafting", "心意制作"),
        craft("main_story_crafting", "主线制作"),
        job("wardrobe", "palette_unlock", "普通色盘"),
        job("wardrobe", "qianhuan", "千幻色盘"),
        // It grants the water and the rings the limited-time activities use.
        window("activity_resources", "活动资源"),
        window("astrology", "占星物语"),
        window("bear", "寻找贪吃熊"),
        job("activities", "produce_activity", "免活复刻"),
        job("activities", "produce_common", "复刻通用物品"),
        window("ring_toss", "套圈"),
        job("activities", "activity_rewards", "活动奖励"),
        window("penglai", "画中蓬莱"),
        job("activities", "brand_atlas", "品牌图鉴"),
        job("activities", "brand_tower", "品牌挑战"),
        // Some of these have no flow in the worker yet and report that they are unsupported.
        job("activities", "collection_fashion", "收集时装奖励"),
        window("activity_sign", "活动签到"),
        window("heart_gift", "心意赠礼"),
        window("balloon_gift", "砰砰寻礼"),
        window("youth_mystery", "青春迷局"),
        window("dress_story", "变装物语"),
        job("activities", "avatar_title_dots", "头像称号红点"),
        window("curious_blind_box", "奇趣盲盒"),
        window("travel_cat", "灵狐游虹野"),
        window("hunt_treasure", "碧海心愿瓶"),
        job("activities", "vvanna_gift", "玩呐礼包"),
        job("activities", "friend_requests", "好友申请"),
        job("activities", "fashion_monthly", "时尚月刊"),
        TaskSpec {
            discovery: true,
            ..job("activities", "activity_discovery", "开放活动")
        },
    ]
}

fn steps() -> impl Iterator<Item = TaskSpec> {
    STEPS.iter().map(|(key, parent, title)| TaskSpec {
        kind: TaskKind::Step,
        parent: Some((*parent).to_owned()),
        ..TaskSpec::new(*key, *title)
    })
}

/// The worker takes used-up attempts for success. Only a count that still shows attempts left
/// speaks against it.
fn status_hook(raw: &str, counts: &Counts) -> Option<Status> {
    if raw != "attempts_exhausted" {
        return None;
    }
    let left = ["remaining", "remaining_attempts"]
        .into_iter()
        .filter_map(|key| counts.get(key).and_then(Value::as_f64))
        .any(|left| left > 0.0);
    Some(if left {
        Status::ResultUnavailable
    } else {
        Status::Complete
    })
}

fn owned<C: FromIterator<String>>(words: &[&str]) -> C {
    words.iter().map(|word| (*word).to_owned()).collect()
}

fn pairs<C: FromIterator<(String, String)>>(texts: &[(&str, &str)]) -> C {
    texts
        .iter()
        .map(|(key, text)| ((*key).to_owned(), (*text).to_owned()))
        .collect()
}

/// Harvested every round: done once this round's own job finished it. The values are what else
/// means that nothing is left.
fn round_tasks() -> BTreeMap<String, BTreeSet<String>> {
    let table: [(&str, &[&str]); 6] = [
        // Only pets that sleep or are ill are left.
        ("pets", &["blocked"]),
        ("endorsement", &[]),
        // The worker reports the job of `endorsement` under this name.
        ("endorsement_maintenance", &[]),
        (
            "main_story_crafting",
            &["waiting_for_stamina", "insufficient_stamina"],
        ),
        ("palette_unlock", &["blocked"]),
        ("qianhuan", &["blocked"]),
    ];
    table
        .into_iter()
        .map(|(key, words)| (key.to_owned(), owned(words)))
        .collect()
}

pub fn catalog() -> Catalog {
    let mut tasks = goals();
    tasks.extend(jobs());
    tasks.extend(steps());
    Catalog::new(CatalogConfig {
        project: "yslzm".to_owned(),
        display_name: "以闪亮之名".to_owned(),
        sections: vec![
            section("cardbook", "事件簿", None),
            section("auto", "日常", None),
            section("craft", "制作", None),
            section("wardrobe", "衣橱", Some("wardrobe_palettes")),
            section("activities", "活动", Some("activities")),
        ],
        tasks,
        phases: pairs(PHASES),
        phase_sections: pairs(&[("daily", "auto")]),
        aliases: pairs(ALIASES),
        status_groups: STATUS_GROUPS
            .iter()
            .map(|(status, words)| (*status, owned(words)))
            .collect(),
        status_hook: Some(Box::new(status_hook)),
        reasons: pairs(REASONS),
        short_reasons: pairs(SHORT_REASONS),
        request_problems: owned(REQUEST_PROBLEMS),
        count_keys: owned(COUNT_KEYS),
        units: owned(UNITS),
        // Nothing more can happen today: today's watering is done and the plants grow on
        // tomorrow, or every attempt the game sells today is bought.
        day_done_reasons: owned(&["daily_growth_complete", "quota_cap"]),
        round_tasks: round_tasks(),
        ..CatalogConfig::default()
    })
    .expect("the checklist of yslzm is consistent")
}

/// The event book has its own times; the activities also wake when the server says so.
pub fn schedule() -> Schedule {
    Schedule::new(ScheduleSpec {
        times: owned(&["04:30", "06:00", "13:15", "21:15"]),
        reset: "05:00".to_owned(),
        slots: vec![("cardbook".to_owned(), owned(&["06:00", "14:00", "22:00"]))],
        dynamic_phases: Some(owned(&["activities"])),
        ..ScheduleSpec::default()
    })
    .expect("the schedule of yslzm is consistent")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn used_up_attempts_are_complete_unless_some_are_left() {
        let catalog = catalog();
        for (counts, expected) in [
            (json!({}), Status::Complete),
            (json!({ "remaining": 0 }), Status::Complete),
            (
                json!({ "remaining": 0, "remaining_attempts": 2 }),
                Status::ResultUnavailable,
            ),
        ] {
            let state = catalog.normalize(Some("attempts_exhausted"), counts.as_object());
            assert_eq!(state, expected, "{counts}");
        }
    }

    #[test]
    fn the_workers_names_lead_to_the_tasks() {
        let catalog = catalog();
        for (name, key) in [
            ("cardbook_daily_actions", "cardbook"),
            ("pet_care", "pets"),
            ("endorsement_maintenance", "endorsement_maintenance"),
            ("bear", "bear"),
        ] {
            assert_eq!(catalog.task_id(name), Some(key));
        }
        assert_eq!(catalog.phase_section("daily"), "auto");
        assert_eq!(catalog.task("open_shop").unwrap().section, "activities");
    }
}
