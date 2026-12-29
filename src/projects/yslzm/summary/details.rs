//! What a run saw on the server: the checklist, single features and its last snapshot.

use jiff::SignedDuration;
use jiff::civil::date;
use serde_json::{Value, json};

use super::super::fields::{Fields, allowed, counts, is, objects, present, rows, set, text, whole};
use super::super::states::{
    CHECKLIST_AVAILABILITY, CHECKLIST_GOALS, CHECKLIST_STATUSES, FEATURE_PROBLEM_STATES,
    FEATURE_REASONS,
};
use super::super::words::has;
use super::{error_type, is_true, iso_day};

/// States of an observation that are no problem.
const OBSERVED: [&str; 14] = [
    "claimable",
    "cleared",
    "closed",
    "complete",
    "needs_claim",
    "no_current_topic",
    "no_coin_reward",
    "topic_list_incomplete",
    "target_reached",
    "unwinnable",
    "no_higher_opponents",
    "battle_confirmed",
    "purchase_confirmed",
    "refresh_confirmed",
];
/// The same, for the sources of red dots only.
const RED_DOT_OBSERVED: [&str; 4] = [
    "outside_draw_window",
    "weekly_quiz_complete",
    "available_activity_rewards_complete",
    "at_daily_limit",
];
const RED_DOT_SOURCES: [&str; 11] = [
    "ui_coin_buttons",
    "lottery_sign_ins",
    "blind_box_workshop",
    "blind_box_draws",
    "lottery_red_envelopes",
    "vvanna_rewards",
    "vvanna_quiz",
    "discount_packages",
    "monthly_sign",
    "social_topic_coins",
    "lottery_sign_coins",
];
const TOPIC_STAGES: [&str; 4] = [
    "topic_catalog",
    "topic_discovery",
    "task_snapshot",
    "task_eligibility",
];
const COUNTS: [&str; 14] = [
    "finished_today",
    "claimable",
    "cleared",
    "unknown",
    "unsupported",
    "ui_task_count",
    "catalog_topics",
    "known_completed_topics",
    "mapped_topics_known_completed",
    "template_missing_completed",
    "reachable_topics",
    "mapped_topics",
    "unmapped_topics",
    "no_reward_topics",
];
const MEMBER_STATES: [&str; 10] = [
    "complete",
    "claimable",
    "available",
    "unavailable",
    "closed",
    "inactive",
    "unknown",
    "entitlement_unknown",
    "last_service_day_ineligible",
    "no_current_offer",
];
const VIP_REASONS: [&str; 7] = [
    "vip_session_or_function_state_missing",
    "vip_reward_observer_unavailable",
    "vip_function_state_missing",
    "vip_entitlement_state_missing",
    "vip_weekly_offer_absent",
    "auto_reward_list_missing",
    "vip_reward_state_missing",
];

/// A field that is one of a few words.
fn one_of<'a>(source: &'a Fields, key: &str, words: &[&str]) -> Option<&'a str> {
    text(source, key).filter(|word| words.contains(word))
}

fn copy_word(value: &mut Fields, source: &Fields, key: &str, words: &[&str]) {
    if let Some(word) = one_of(source, key, words) {
        set(value, key, word);
    }
}

fn copy_flag(value: &mut Fields, source: &Fields, key: &str) {
    if let Some(flag) = source.get(key).and_then(Value::as_bool) {
        set(value, key, flag);
    }
}

/// The full daily checklist. It is complete only when every goal was tried and says so.
pub fn checklist(value: Option<&Value>) -> Option<Fields> {
    let value = value?.as_object()?;
    if !is(value, "scope", "full_daily") {
        return None;
    }
    let listed = value.get("goals").and_then(Value::as_object);
    let mut goals = Fields::new();
    let mut attempted = is_true(value, "attempted");
    let mut complete = is_true(value, "complete");
    for (goal, keys) in CHECKLIST_GOALS {
        let source = listed.and_then(|goals| goals.get(*goal));
        let Some(source) = source.and_then(Value::as_object) else {
            attempted = false;
            continue;
        };
        let mut row = Fields::new();
        let status = allowed(source, "status", CHECKLIST_STATUSES);
        if let Some(status) = status {
            set(&mut row, "status", status);
        }
        if let Some(open) = allowed(source, "availability", CHECKLIST_AVAILABILITY) {
            set(&mut row, "availability", open);
        }
        copy_flag(&mut row, source, "attempted");
        if let Some(found) = source.get("counts").and_then(Value::as_object) {
            let mut kept = Fields::new();
            for key in *keys {
                if let Some(count) = whole(found.get(*key), 0, i64::MAX) {
                    set(&mut kept, key, count);
                }
            }
            set(&mut row, "counts", kept);
        }
        attempted &= is_true(source, "attempted");
        complete &= status == Some("complete");
        set(&mut goals, goal, row);
    }
    let mut result = Fields::new();
    set(&mut result, "scope", "full_daily");
    set(&mut result, "attempted", attempted);
    set(&mut result, "complete", attempted && complete);
    set(&mut result, "goals", goals);
    Some(result)
}

/// Fixed evidence of what is done, and kinds of trouble; never a reply.
pub fn feature_details(summary: &Fields) -> Fields {
    let mut result = Fields::new();
    if let Some(source) = summary.get("red_dot_sources").and_then(Value::as_object) {
        set(&mut result, "red_dot_sources", red_dots(source));
    }
    for (key, field) in [
        ("atlas_daily", "atlas_daily"),
        ("social_topic_coins", "social_topic_coins"),
        ("member_rewards", "member_reward_status"),
        ("daily_execution", "daily_execution"),
        ("daily_reward_collection", "daily_reward_collection"),
        ("arena_climb", "arena_climb"),
    ] {
        let source = match summary.get(field) {
            Some(Value::Array(rows)) if key.starts_with("daily_") => objects(rows).next_back(),
            source => source.and_then(Value::as_object),
        };
        if let Some(source) = source {
            set(&mut result, key, observed(key, source));
        }
    }
    result
}

fn is_observed(word: &str) -> bool {
    has(FEATURE_PROBLEM_STATES, word) || OBSERVED.contains(&word)
}

fn red_dots(source: &Fields) -> Fields {
    let mut sources = Fields::new();
    for name in RED_DOT_SOURCES {
        let Some(row) = source.get(name).and_then(Value::as_object) else {
            continue;
        };
        let keys = ["claimable", "claimable_count", "unknown", "unsupported"];
        let mut item = counts(row, keys);
        let status = text(row, "status")
            .filter(|word| is_observed(word) || RED_DOT_OBSERVED.contains(word))
            .unwrap_or("unknown");
        set(&mut item, "status", status);
        copy_word(&mut item, row, "reason", FEATURE_REASONS);
        copy_word(&mut item, row, "failure_stage", &TOPIC_STAGES);
        set(&mut sources, name, item);
    }
    let mut value = Fields::new();
    set(&mut value, "status", "partial_scope_observed");
    set(&mut value, "sources", sources);
    for name in ["all_home_badges", "local_unread_markers"] {
        let states = ["cleared", "unknown", "unverified"];
        copy_word(&mut value, source, name, &states);
    }
    value
}

fn observed(key: &str, source: &Fields) -> Fields {
    let mut value = counts(source, COUNTS);
    let status = text(source, "status")
        .filter(|word| is_observed(word))
        .unwrap_or("unknown");
    set(&mut value, "status", status);
    if key == "social_topic_coins" {
        let targets = missing_templates(rows(source.get("missing_template_targets")));
        if !targets.is_empty() {
            set(&mut value, "missing_template_targets", targets);
        }
    }
    let evidence = ["complete", "partial", "none_known", "unavailable"];
    copy_word(&mut value, source, "completion_evidence_status", &evidence);
    let lists = [
        "complete",
        "incomplete",
        "not_observed",
        "expired",
        "context_changed",
        "query_failed",
    ];
    copy_word(&mut value, source, "topic_list_status", &lists);
    copy_word(&mut value, source, "reason", FEATURE_REASONS);
    copy_word(&mut value, source, "topic_list_reason", FEATURE_REASONS);
    copy_word(&mut value, source, "failure_stage", &TOPIC_STAGES);
    if let Some(error) = error_type(source, "error_type") {
        let more = [
            "AttributeError",
            "HTTPError",
            "URLError",
            "CalledProcessError",
        ];
        let error = one_of(source, "error_type", &more).unwrap_or(error);
        set(&mut value, "error_type", error);
    }
    copy_flag(&mut value, source, "list_complete");
    copy_flag(&mut value, source, "claimable");
    if key == "member_rewards" {
        for field in [
            "ordinary_30_daily",
            "big_68_daily",
            "seven_day_status",
            "vip_daily_status",
            "vip_weekly_status",
        ] {
            copy_word(&mut value, source, field, &MEMBER_STATES);
        }
        for field in ["vip_daily_reason", "vip_weekly_reason"] {
            copy_word(&mut value, source, field, &VIP_REASONS);
        }
    }
    value
}

/// Topics whose task has no template, each once.
fn missing_templates(rows: &[Value]) -> Vec<Value> {
    const MAX_ID: i64 = 0x7fff_ffff;
    let mut targets = Vec::new();
    for row in objects(&rows[..rows.len().min(16)]) {
        let topic = whole(row.get("topic_id"), 1, MAX_ID);
        let task = whole(row.get("task_id"), 1, MAX_ID);
        if let (Some(topic), Some(task)) = (topic, task) {
            let target = json!({ "topic_id": topic, "task_id": task });
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
    }
    targets
}

/// When and why the worker took its last look, if its clock and its game day agree.
pub fn report_snapshot(value: Option<&Value>) -> Option<Fields> {
    const HOUR: i64 = 60 * 60;
    let value = value?.as_object()?;
    if !is_true(value, "report_only") {
        return None;
    }
    let source = one_of(value, "source", &["login", "before_close", "manual"])?;
    let day = iso_day(value, "game_day")?;
    let stamp = whole(value.get("observed_server_time"), 1, (1 << 32) - 1)?;
    // The server's clock is Beijing's; its day starts at five.
    let epoch = date(1970, 1, 1).at(0, 0, 0, 0);
    let after = |seconds| epoch.checked_add(SignedDuration::from_secs(seconds)).ok();
    if after(stamp + 3 * HOUR)?.date().to_string() != day {
        return None;
    }
    let mut result = Fields::new();
    set(&mut result, "source", source);
    set(&mut result, "game_day", day);
    set(&mut result, "observed_server_time", stamp);
    set(&mut result, "report_only", true);
    let shown = format!("{}+08:00", after(stamp + 8 * HOUR)?);
    set(&mut result, "observed_at", shown);
    if present(value, "capture_error_type").is_some() {
        let error = error_type(value, "capture_error_type").unwrap_or("OtherError");
        set(&mut result, "capture_error_type", error);
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_snapshot_belongs_to_the_day_its_clock_shows() {
        let snapshot = |stamp: i64| {
            report_snapshot(Some(&json!({
                "report_only": true, "source": "login", "game_day": "2026-12-05",
                "observed_server_time": stamp,
            })))
        };
        // Five in the morning in Beijing.
        let found = snapshot(1_796_418_000).unwrap();
        assert_eq!(found["observed_at"], "2026-12-05T05:00:00+08:00");
        assert_eq!(snapshot(1_796_417_999), None);
    }

    #[test]
    fn a_checklist_with_a_goal_left_out_is_not_complete() {
        let mut goals = Fields::new();
        for (goal, _) in CHECKLIST_GOALS {
            set(
                &mut goals,
                goal,
                json!({ "status": "complete", "attempted": true, "counts": { "private": 1 } }),
            );
        }
        let read = |goals: &Fields| {
            checklist(Some(&json!({
                "scope": "full_daily", "attempted": true, "complete": true, "goals": goals,
            })))
            .unwrap()
        };
        let whole = read(&goals);
        assert_eq!(whole["complete"], true);
        assert_eq!(whole["goals"]["arena"]["counts"], json!({}));
        goals.remove("arena");
        let short = read(&goals);
        assert_eq!(
            (&short["attempted"], &short["complete"]),
            (&json!(false), &json!(false))
        );
    }
}
